// 실제 Naru 엔진에서 파일, 볼륨 백업과 복원, 컨테이너 설정 변경을 확인한다. 엔진이 실행 중이고 busybox:1.37 이미지가 있어야 한다.
// 서버는 임시 데이터 폴더와 포트로 따로 띄우고, naru-verify-* 이름으로 만든 리소스만 지운다.
// 실행: npm run build && cargo build -p naru && node tests/files-live.mjs
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { chromium } from '@playwright/test';

const IMAGE = 'busybox:1.37';
const id = 'naru-verify-' + randomBytes(3).toString('hex');
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'naru-files-'));
const port = 49390;
const docker = (...args) =>
  execFileSync('wsl.exe', ['-d', 'naru', '--', 'docker', ...args], { encoding: 'utf8' }).trim();
const quiet = (...args) => {
  try {
    docker(...args);
  } catch {
    // 이미 없는 리소스다.
  }
};
const containers = [id, id + '-busy', id + '-dns', id + '-off'];
const volumes = [id + '-a', id + '-b'];

const config = path.join(root, '.config', 'Naru');
fs.mkdirSync(config, { recursive: true });
fs.writeFileSync(path.join(config, 'app.json'), JSON.stringify({ port, onboarded: true }));
fs.writeFileSync(path.join(config, 'settings.json'), JSON.stringify({ autoStart: false }));
const server = spawn('target/debug/naru.exe', ['--serve'], {
  windowsHide: true,
  env: { ...process.env, NARU_DATA_DIR: root, USERPROFILE: root, NARU_API_ONLY: '1' },
  stdio: ['ignore', 'pipe', 'pipe'],
});
let output = '';
server.stdout.on('data', (d) => (output += d));
server.stderr.on('data', (d) => (output += d));
const base = `http://127.0.0.1:${port}`;
let token;
const request = (route, options = {}) =>
  fetch(base + '/api' + route, {
    ...options,
    headers: { 'X-Naru-Token': token, ...options.headers },
  });
async function api(route, options) {
  const response = await request(route, options);
  const body = await response.json();
  assert.ok(response.ok, `${route}: ${JSON.stringify(body)}`);
  return body;
}
async function job(type, payload) {
  const { id: jobId } = await api('/jobs', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ type, payload }),
  });
  for (let i = 0; i < 180; i++) {
    const { job: current, log } = await api('/jobs/' + jobId);
    if (['succeeded', 'failed'].includes(current.state)) return { ...current, log };
    await delay(500);
  }
  throw new Error(type + ' timed out');
}
const inspect = (name) => JSON.parse(docker('inspect', name))[0];
const passed = (text) => console.log('PASS', text);
const q = encodeURIComponent;

let browser;
try {
  const tokenFile = path.join(root, 'session.token');
  for (let i = 0; i < 300; i++) {
    if (server.exitCode !== null) throw new Error('server exited:\n' + output);
    if (fs.existsSync(tokenFile) && (await fetch(base).catch(() => null))) break;
    await delay(200);
  }
  token = fs.readFileSync(tokenFile, 'utf8').trim();
  for (const volume of volumes)
    assert.equal((await job('createVolume', { name: volume })).state, 'succeeded');
  docker(
    'run',
    '-d',
    '--name',
    id,
    '-p',
    '127.0.0.1:49391:80',
    '-v',
    `${volumes[0]}:/data`,
    '-e',
    'KEEP=1',
    '--label',
    'verify=yes',
    '--restart',
    'on-failure:3',
    IMAGE,
    'sleep',
    '3600',
  );
  docker('run', '-d', '--name', id + '-busy', '-p', '127.0.0.1:49392:80', IMAGE, 'sleep', '3600');
  docker('run', '-d', '--name', id + '-dns', '--dns', '1.1.1.1', IMAGE, 'sleep', '3600');

  // 1. 바이너리 파일은 바이트 그대로 오간다.
  const binary = randomBytes(3_000_000);
  for (const target of [`/volumes/${volumes[0]}`, `/containers/${id}`]) {
    const raw = `${target}/files/raw?path=${q('/한글 이름.bin')}`;
    await api(raw, { method: 'PUT', body: binary });
    const received = Buffer.from(await (await request(raw)).arrayBuffer());
    assert.ok(received.equals(binary), target);
    const list = await api(`${target}/files?path=/`);
    assert.equal(list.entries.find((e) => e.name === '한글 이름.bin').size, binary.length);
    const text = await request(`${target}/files/content?path=${q('/한글 이름.bin')}`);
    assert.equal(text.ok, false);
    await api(`${target}/files?path=${q('/한글 이름.bin')}`, { method: 'DELETE' });
  }
  passed('binary upload, download, listing and delete in a volume and a container');

  // 2. 백업과 복원은 소유자, 권한과 링크를 지킨다.
  docker(
    'exec',
    id,
    'sh',
    '-c',
    'echo secret > /data/pw && chown 999:998 /data/pw && chmod 600 /data/pw && ln -s pw /data/link',
  );
  const { url } = await api(`/volumes/${volumes[0]}/export`, { method: 'POST' });
  const archive = Buffer.from(await (await fetch(base + url)).arrayBuffer());
  assert.equal((await fetch(base + url)).ok, false, 'a ticket must work once');
  await api(`/volumes/${volumes[1]}/import`, { method: 'POST', body: archive });
  assert.equal(
    docker(
      'run',
      '--rm',
      '-v',
      `${volumes[1]}:/v`,
      IMAGE,
      'sh',
      '-c',
      'stat -c "%u:%g %a" /v/pw; readlink /v/link; cat /v/pw',
    ),
    '999:998 600\npw\nsecret',
  );
  const broken = await request(`/volumes/${volumes[1]}/import`, {
    method: 'POST',
    body: archive.subarray(0, 60),
  });
  assert.equal(broken.ok, false, 'a cut archive must be refused');
  passed('volume backup and restore keep owner, mode and links; one-time ticket');

  // 3. 설정 변경: 성공하면 새 설정, 실패하면 원래 컨테이너가 그대로 실행된다.
  const update = (changes) => ({
    id,
    image: IMAGE,
    name: id,
    restart: 'on-failure',
    env: ['KEEP=1', 'ADDED=2'],
    command: ['sleep', '3600'],
    ports: [{ host: 49391, container: 80, protocol: 'tcp', hostIp: '127.0.0.1' }],
    mounts: [{ source: volumes[0], target: '/data', readOnly: false }],
    ...changes,
  });
  const before = inspect(id);
  const changed = await job('updateContainer', update({}));
  assert.equal(changed.state, 'succeeded', changed.log);
  const after = inspect(id);
  assert.notEqual(after.Id, before.Id);
  assert.equal(after.State.Running, true);
  assert.ok(after.Config.Env.includes('ADDED=2') && after.Config.Labels.verify === 'yes');
  assert.equal(after.HostConfig.RestartPolicy.MaximumRetryCount, 3);
  assert.equal(docker('exec', id, 'cat', '/data/pw'), 'secret');

  const portTaken = await job(
    'updateContainer',
    update({ ports: [{ host: 49392, container: 80, protocol: 'tcp', hostIp: '127.0.0.1' }] }),
  );
  assert.equal(portTaken.state, 'failed');
  assert.equal(inspect(id).Id, after.Id, portTaken.log);
  assert.equal(inspect(id).State.Running, true, portTaken.log);
  const started = inspect(id).State.StartedAt;
  const noImage = await job('updateContainer', update({ image: 'localhost:1/none:none' }));
  assert.equal(noImage.state, 'failed');
  assert.equal(inspect(id).State.StartedAt, started, 'a missing image must not stop the container');
  assert.equal(inspect(id).Id, after.Id);
  const dns = inspect(id + '-dns');
  const refused = await job(
    'updateContainer',
    update({ id: id + '-dns', name: id + '-dns', ports: [], mounts: [] }),
  );
  assert.equal(refused.state, 'failed');
  assert.equal(
    inspect(id + '-dns').State.StartedAt,
    dns.State.StartedAt,
    'a refused update must not touch the container',
  );
  assert.equal(
    docker('ps', '-a', '--filter', 'name=naru-new', '--format', '{{.Names}}').includes(id),
    false,
  );
  passed('container update: success, port conflict, missing image and unsupported option');

  // 4. 브라우저: 보안 정책 위반이 없고, 파일 업로드와 다운로드, 삭제, 터미널과 편집 양식이 동작한다.
  docker('create', '--name', id + '-off', '-p', '127.0.0.1:49393:80', IMAGE, 'sleep', '1');
  browser = await chromium.launch({ channel: 'chrome', headless: true });
  const page = await browser.newPage({
    viewport: { width: 1440, height: 900 },
    acceptDownloads: true,
  });
  const problems = [];
  page.on('pageerror', (e) => problems.push(e.message));
  page.on(
    'console',
    (m) => /Content Security Policy|Refused to/i.test(m.text()) && problems.push(m.text()),
  );
  await page.addInitScript(() => localStorage.setItem('naru.language', 'ko'));
  await page.goto(`${base}/containers/${id}#naru-token=${token}`);
  await page.getByRole('button', { name: '터미널', exact: true }).click();
  await page.getByRole('status').filter({ hasText: '연결됨' }).waitFor({ timeout: 60000 });
  await page.getByRole('button', { name: '파일', exact: true }).click();
  await page.getByText('etc', { exact: true }).first().waitFor({ timeout: 60000 });
  const local = path.join(root, 'ui.bin');
  fs.writeFileSync(local, binary);
  await page.locator('input[type=file]').first().setInputFiles(local);
  await page.getByText('ui.bin', { exact: true }).first().waitFor({ timeout: 60000 });
  const row = page
    .locator('div')
    .filter({ has: page.getByRole('button', { name: /ui\.bin/ }) })
    .last();
  const [file] = await Promise.all([
    page.waitForEvent('download', { timeout: 60000 }),
    row.getByRole('button', { name: '다운로드', exact: true }).click(),
  ]);
  assert.ok(fs.readFileSync(await file.path()).equals(binary));
  await row.getByRole('button', { name: '삭제', exact: true }).click();
  const dialog = page.getByRole('dialog');
  await dialog.locator('button[type=submit]').click();
  await dialog.waitFor({ state: 'detached', timeout: 60000 });
  await page.getByText('ui.bin', { exact: true }).waitFor({ state: 'detached', timeout: 60000 });
  passed('browser: terminal, binary upload and download, delete closes its dialog');

  await page.goto(`${base}/containers/${id}-off`);
  await page.getByRole('button', { name: '설정 변경', exact: true }).click();
  await page.waitForFunction(() =>
    [...document.querySelectorAll('[role=dialog] input')].some(
      (i) => i.value === '127.0.0.1:49393:80',
    ),
  );
  for (const route of [
    '/',
    '/images',
    '/volumes',
    '/networks',
    '/settings',
    '/diagnostics',
    '/jobs',
    '/snapshots',
  ]) {
    await page.goto(base + route);
    await page.locator('main').waitFor();
    await delay(400);
  }
  assert.deepEqual(problems, []);
  // 브라우저는 HTTPS(Tailscale 접속)에서만 brotli를 요청하므로 헤더를 직접 지정해 확인한다.
  const [, script] = /src="(\/assets\/[^"]+\.js)"/.exec(await (await fetch(base)).text());
  const compressed = await fetch(base + script, { headers: { 'Accept-Encoding': 'br' } });
  assert.equal(compressed.headers.get('content-encoding'), 'br');
  passed(
    'browser: a stopped container keeps its ports in the form; no policy violations or errors; brotli assets',
  );
} catch (error) {
  // 실패한 순간의 화면을 남긴다.
  await browser?.contexts()[0]?.pages()[0]?.screenshot({ path: '.local/files-live.png' });
  throw error;
} finally {
  await browser?.close();
  server.kill();
  for (const name of containers) quiet('rm', '-f', '-v', name);
  for (const name of volumes) quiet('volume', 'rm', name);
  await delay(500);
  fs.rmSync(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  console.log(
    'left behind:',
    docker('ps', '-a', '--filter', `name=${id}`, '-q') +
      docker('volume', 'ls', '--filter', `name=${id}`, '-q') || 'nothing',
  );
}

// The screens keep the last list while the engine does not answer, and an outdated list takes no actions.
// Usage: npm run build && node tests/engine-status-ui.mjs
import assert from 'node:assert/strict';
import { chromium, expect } from '@playwright/test';
import { preview } from 'vite';

const server = await preview({ preview: { host: '127.0.0.1', port: 0 } });
const browser = await chromium.launch({ channel: 'chrome', headless: true });
const page = await browser.newPage({ locale: 'ko-KR', viewport: { width: 1536, height: 900 } });
await page.clock.install();
await page.addInitScript(() => localStorage.setItem('naru.language', 'ko'));
const jobs = [];
const errors = [];
const data = {
  session: { token: 'test' },
  engines: { selected: 'local', profiles: [] },
  'onboarding/state': { onboarded: true },
  status: { ready: true, installed: true, managed: true, running: true, pollSeconds: 5 },
  containers: ['alpha', 'beta'].map((name, i) => ({
    Id: (i ? 'b' : 'a').repeat(64),
    Names: ['/' + name],
    Image: 'example',
    State: 'running',
    Status: 'Up',
    Ports: [],
    Labels: {},
  })),
  jobs,
};
let release;
let listHeld = null;
page.on('pageerror', (err) => errors.push(err.message));
await page.route('**/api/**', async (route) => {
  const req = route.request();
  const key = new URL(req.url()).pathname.slice(5);
  if (key === 'jobs' && req.method() === 'POST') {
    const { type, payload } = req.postDataJSON();
    const job = {
      id: 'job-1',
      type,
      action: payload.action,
      createdAt: new Date().toISOString(),
      containerIds: [payload.id],
      state: 'running',
    };
    jobs.push(job);
    return route.fulfill({ json: job });
  }
  if (key === 'containers' && listHeld) await listHeld;
  return route.fulfill({ json: data[key] ?? [] });
});
const stop = (name) => page.getByRole('button', { name: name + ' 중지' });
const checking = page.getByText('엔진 응답을 확인하고 있습니다', { exact: false });
const off = page.getByRole('heading', { name: 'Naru 엔진이 꺼져 있습니다' });
const waiting = page.getByRole('heading', { name: 'Naru 엔진의 응답을 확인하는 중입니다' });
const window_ = (hidden) =>
  page.evaluate(
    (hidden) => window.dispatchEvent(new CustomEvent('naru-window', { detail: { hidden } })),
    hidden,
  );
const healthy = data.status;
try {
  await page.goto(server.resolvedUrls.local[0]);
  await expect(stop('alpha')).toBeEnabled({ timeout: 10_000 });

  // A check that fails while the distribution runs keeps the list, but takes no new work.
  data.status = { ...healthy, ready: false, error: '명령 제한 시간 5초 초과: wsl.exe' };
  await page.clock.runFor(6000);
  await expect(checking).toBeVisible();
  await expect(stop('alpha')).toBeDisabled();
  assert.equal(await off.count(), 0);
  data.status = healthy;
  await page.clock.runFor(4000);
  await expect(checking).toHaveCount(0);
  await expect(stop('alpha')).toBeEnabled();

  // An engine silent for over a minute can be started again, without being called stopped.
  data.status = { ...healthy, ready: false, error: 'x' };
  for (let i = 0; i < 24; i++) {
    await page.clock.runFor(3000);
    await page.evaluate(() => new Promise((done) => queueMicrotask(done)));
  }
  await expect(waiting).toBeVisible();
  await expect(page.getByRole('button', { name: 'Naru 엔진 시작' })).toBeEnabled();
  data.status = { ...healthy, ready: false, running: false };
  await page.clock.runFor(4000);
  await expect(off).toBeVisible();
  data.status = healthy;
  await page.clock.runFor(6000);
  await expect(stop('beta')).toBeEnabled();

  // Back from the tray after hours: beta is gone, and nothing can be stopped until the list is new.
  await window_(true);
  await page.clock.fastForward('10:00:00');
  data.containers = data.containers.slice(0, 1);
  listHeld = new Promise((done) => (release = done));
  await window_(false);
  await expect(stop('beta')).toBeDisabled();
  await expect(stop('alpha')).toBeDisabled();
  listHeld = null;
  release();
  await expect(stop('beta')).toHaveCount(0);
  await expect(stop('alpha')).toBeEnabled();

  // Stopping a container that was already gone is told as a notice, not as a failure.
  await stop('alpha').click();
  Object.assign(jobs[0], {
    state: 'succeeded',
    notice: '이미 삭제된 컨테이너입니다. 목록을 갱신했습니다.',
  });
  data.containers = [];
  await page.clock.runFor(2000);
  await expect(
    page.getByText('컨테이너 작업 완료 | 이미 삭제된 컨테이너입니다.', { exact: false }),
  ).toBeVisible();
  await expect(stop('alpha')).toHaveCount(0);
  assert.deepEqual(errors, []);
  console.log('Engine status UI passed');
} catch (e) {
  console.log((await page.locator('body').innerText()).slice(0, 800));
  throw e;
} finally {
  await browser.close();
  await server.close();
}

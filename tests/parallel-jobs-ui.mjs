import assert from 'node:assert/strict';
import { chromium, expect } from '@playwright/test';
import { preview } from 'vite';

const server = await preview({ preview: { host: '127.0.0.1', port: 0 } });
const browser = await chromium.launch({ channel: 'chrome', headless: true });
const page = await browser.newPage({ locale: 'ko-KR', viewport: { width: 1536, height: 900 } });
const jobs = [];
const containers = ['alpha', 'beta'].map((name, i) => ({
  Id: (i ? 'b' : 'a').repeat(64),
  Names: ['/' + name],
  Image: 'example',
  State: 'running',
  Status: 'Up',
  Ports: [],
  Labels: {},
}));
const data = {
  session: { token: 'test' },
  engines: { selected: 'local', profiles: [] },
  'onboarding/state': { onboarded: true },
  status: { ready: true, managed: true, running: true, pollSeconds: 5 },
  containers,
  jobs,
};
page.on('pageerror', (err) => console.error(err.message));
try {
  await page.route('**/api/**', async (route) => {
    const req = route.request();
    const key = new URL(req.url()).pathname.slice(5);
    if (key === 'jobs' && req.method() === 'POST') {
      const { type, payload } = req.postDataJSON();
      const job = {
        id: String(jobs.length),
        type,
        action: payload.action,
        createdAt: new Date().toISOString(),
        containerIds: [payload.id],
        state: jobs.length ? 'queued' : 'running',
      };
      jobs.push(job);
      return route.fulfill({ json: job });
    }
    return route.fulfill({ json: data[key] ?? [] });
  });
  await page.goto(server.resolvedUrls.local[0]);
  const stop = (name) => page.getByRole('button', { name: new RegExp(name + ' (중지|Stop)', 'i') });
  await stop('alpha').click({ timeout: 6000 });
  await expect(stop('alpha')).toBeDisabled();
  await expect(stop('beta')).toBeEnabled();
  await stop('beta').click({ timeout: 3000 });
  await expect(page.getByText(/실행 중 1개 .*대기 중 1개|1 running .*1 queued/)).toBeVisible();
  assert.deepEqual(
    jobs.map((j) => j.containerIds[0]),
    containers.map((c) => c.Id),
  );
  jobs[0].error = 'Test failure';
  jobs[0].state = 'failed';
  jobs[1].state = 'running';
  await expect(stop('alpha')).toBeEnabled();
  await expect(stop('beta')).toBeDisabled();
  assert.equal(await page.getByRole('dialog').count(), 0);
  await expect(page.getByText(/Test failure/)).toBeVisible();
  await page.goto(server.resolvedUrls.local[0] + 'jobs');
  await expect(page.getByText(/(중지|Stop) .*bbbbbbbbbbbb/)).toBeVisible();
  console.log('Parallel UI passed');
} catch (e) {
  console.log((await page.locator('body').innerText()).slice(0, 600));
  throw e;
} finally {
  await browser.close();
  await server.close();
}

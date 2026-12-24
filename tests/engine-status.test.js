import assert from 'node:assert/strict';
import test from 'node:test';
import { isOutdated, steadyStatus } from '../src/engine-status.js';

const ready = { installed: true, running: true, ready: true };
const silent = { installed: true, running: true, ready: false, error: '시간 초과' };
const stopped = { installed: true, running: false, ready: false };

test('응답이 늦은 엔진은 꺼진 것으로 보지 않고 마지막 화면을 지킨다', () => {
  const first = steadyStatus(ready, silent, 1000);
  assert.equal(first.ready, true);
  assert.equal(first.checking, 1000);
  const second = steadyStatus(first, silent, 31_000);
  assert.equal(second.checking, 1000);
  assert.equal(steadyStatus(second, ready, 32_000).checking, undefined);
});

test('응답 없음이 1분을 넘기면 다시 시작할 수 있게 실제 상태를 보여 준다', () => {
  const held = steadyStatus(ready, silent, 1000);
  const shown = steadyStatus(held, silent, 62_000);
  assert.equal(shown, silent);
  assert.equal(steadyStatus(shown, silent, 65_000), silent);
});

test('꺼진 엔진과 처음부터 응답하지 않은 엔진은 그대로 전한다', () => {
  assert.equal(steadyStatus(ready, stopped, 1000), stopped);
  assert.equal(steadyStatus(undefined, silent, 1000), silent);
});

test('여러 번 갱신을 놓친 목록만 오래된 것으로 본다', () => {
  assert.equal(isOutdated(0, 5, 10_000), false);
  assert.equal(isOutdated(0, 5, 15_001), true);
  assert.equal(isOutdated(0, 60, 120_000), false);
  assert.equal(isOutdated(0, 60, 180_001), true);
});

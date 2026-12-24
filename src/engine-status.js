// 엔진 상태와 목록이 실제와 어긋날 때 화면이 무엇을 보여 줄지 정한다.

// 응답이 늦은 엔진을 꺼진 것으로 보지 않고 마지막 화면을 지키는 시간.
const HOLD_MS = 60_000;

// 배포판이 실행 중인데 상태 조회만 실패하면(running && !ready) 엔진이 바쁘거나 WSL이 느린 것이다.
// 직전까지 정상이었다면 목록을 그대로 두고 checking으로 표시한다. 꺼진 엔진은 running이 false라 바로 드러난다.
export function steadyStatus(previous, next, now = Date.now()) {
  if (next.ready || !next.running || !previous?.ready) return next;
  const checking = previous.checking || now;
  if (now - checking > HOLD_MS) return next;
  return { ...next, ready: true, checking };
}

// 창을 숨긴 동안에는 목록을 갱신하지 않는다. 몇 번의 갱신을 놓친 목록이면 이미 없는 대상이 남아 있을 수 있다.
export function isOutdated(updatedAt, pollSeconds = 5, now = Date.now()) {
  return now - updatedAt > Math.max(15_000, pollSeconds * 3000);
}

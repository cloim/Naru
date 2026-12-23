// 화면 코드보다 먼저 실행되어 준비 상태와 시작 오류를 보여 준다. 보안 정책이 페이지 안의 스크립트를 막으므로 파일로 둔다.
window.__setBootStatus = function (msg, isError) {
  const el = document.getElementById('boot-debug');
  if (!el) return;
  el.innerText = msg;
  if (isError) el.style.color = '#f87171';
};
window.addEventListener('error', (e) => {
  window.__setBootStatus('오류: ' + (e.message || e), true);
});
window.addEventListener('unhandledrejection', (e) => {
  const r = e.reason;
  window.__setBootStatus('비동기 오류: ' + (r?.message || r?.error || r), true);
});

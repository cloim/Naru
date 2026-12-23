let token;
let binding;
let bindingLoad;
const SESSION_TOKEN_KEY = 'naru.session.token';

function bootstrapToken() {
  if (typeof globalThis.__NARU_TOKEN__ === 'string' && globalThis.__NARU_TOKEN__) {
    return globalThis.__NARU_TOKEN__;
  }
  if (typeof window !== 'undefined') {
    const hash = window.location.hash || '';
    const match = hash.match(/(?:^#|&)naru-token=([a-f0-9]{16,128})(?:&|$)/i);
    if (match) {
      const found = match[1];
      try {
        window.sessionStorage.setItem(SESSION_TOKEN_KEY, found);
      } catch {}
      const rest = hash
        .replace(/^#/, '')
        .split('&')
        .filter((part) => part && !part.startsWith('naru-token='))
        .join('&');
      const clean = window.location.pathname + window.location.search + (rest ? '#' + rest : '');
      window.history.replaceState(null, '', clean);
      return found;
    }
    try {
      const saved = window.sessionStorage.getItem(SESSION_TOKEN_KEY);
      if (saved) return saved;
    } catch {}
  }
  return null;
}
async function parseJson(response) {
  const text = await response.text();
  if (!text || !text.trim()) return {};
  try {
    return JSON.parse(text);
  } catch {
    return { error: text };
  }
}

export const isRemoteEngine = () => binding?.id && binding.id !== 'local';
export const engineStorageKey = (key) =>
  binding && binding.id !== 'local' ? `${key}.${binding.scopeId || binding.id}` : key;
export async function engineBinding() {
  if (!bindingLoad)
    bindingLoad = (async () => {
      if (globalThis.__setBootStatus) globalThis.__setBootStatus('엔진 목록 조회 중...');
      const response = await fetch('/api/engines', { headers: { 'X-Naru-Token': token } });
      const cfg = await parseJson(response);
      if (!response.ok) {
        throw new Error(cfg.error || '연결 프로필을 조회할 수 없습니다.');
      }
      const id = cfg.selected;
      binding = id === 'local' ? { id, name: '로컬 WSL' } : cfg.profiles?.find((p) => p.id === id);
      if (!binding) throw new Error('연결 대상을 다시 선택해 주세요.');
      if (globalThis.__setBootStatus) globalThis.__setBootStatus(`엔진 선택됨: ${binding.name}`);
      return binding;
    })().catch((e) => {
      bindingLoad = null;
      if (globalThis.__setBootStatus) globalThis.__setBootStatus(`엔진 조회 오류: ${e.message}`, true);
      throw e;
    });
  return bindingLoad;
}
export function engineHeaders() {
  return {
    'X-Naru-Engine': binding?.id || 'local',
    'X-Naru-Engine-Revision': binding?.revision || '',
  };
}
// 토큰과 엔진 헤더를 붙여 요청하고, 실패하면 서버가 알려 준 이유로 예외를 던진다. body는 JSON 값이나 Blob(파일)이다.
async function request(route, options = {}, renewed = false) {
  if (!token) {
    token = bootstrapToken();
  }
  if (!token) {
    if (globalThis.__setBootStatus) globalThis.__setBootStatus('세션 토큰 요청 중...');
    const sessionRes = await fetch('/api/session');
    const sessionData = await parseJson(sessionRes);
    if (!sessionRes.ok || !sessionData.token) {
      const err =
        sessionRes.status === 403
          ? '로컬 브라우저 접속에는 세션 토큰이 필요합니다. Naru 앱 창에서 열거나 #naru-token 링크로 접속해 주세요.'
          : sessionData.error ||
            `세션 토큰 요청 실패 (HTTP ${sessionRes.status}). 백엔드 서버(49170) 실행 상태를 확인해 주세요.`;
      if (globalThis.__setBootStatus) globalThis.__setBootStatus(err, true);
      throw new Error(err);
    }
    token = sessionData.token;
  }
  if (!route.startsWith('/engines')) await engineBinding();
  if (globalThis.__setBootStatus) globalThis.__setBootStatus(`API 요청: ${route}`);
  const response = await fetch('/api' + route, {
    ...options,
    headers: {
      'Content-Type': 'application/json',
      'X-Naru-Token': token,
      ...engineHeaders(),
      ...options.headers,
    },
    body:
      options.body === undefined || options.body instanceof Blob
        ? options.body
        : JSON.stringify(options.body),
  });
  // 서버가 재시작되면 세션 토큰이 바뀐다. 원격(https) 세션은 토큰을 한 번 다시 받아 재시도한다.
  if (response.status === 401 && !renewed) {
    token = null;
    try {
      window.sessionStorage.removeItem(SESSION_TOKEN_KEY);
    } catch {}
    if (typeof window !== 'undefined' && window.location.protocol === 'https:') {
      return request(route, options, true);
    }
  }
  if (!response.ok) {
    const json = await parseJson(response);
    const err = json.error || `HTTP ${response.status}`;
    if (globalThis.__setBootStatus) globalThis.__setBootStatus(`API 오류 (${route}): ${err}`, true);
    throw new Error(err);
  }
  return response;
}
export async function api(route, options) {
  return parseJson(await request(route, options));
}
export const uploadFile = (route, file, method = 'PUT') =>
  request(route, {
    method,
    body: file,
    headers: { 'Content-Type': 'application/octet-stream' },
  }).then(parseJson);
export function saveBlob(blob, name) {
  const url = URL.createObjectURL(blob);
  const link = document.createElement('a');
  link.href = url;
  link.download = name;
  document.body.append(link);
  link.click();
  link.remove();
  // 바로 지우면 큰 파일은 저장이 시작되기 전에 주소가 사라질 수 있다.
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}
export async function downloadFile(route, name) {
  saveBlob(await (await request(route)).blob(), name);
}
// 볼륨은 클 수 있으므로 메모리에 담지 않고, 한 번만 쓸 수 있는 주소를 받아 브라우저가 바로 저장하게 한다.
export async function downloadVolume(name) {
  const { url } = await api(`/volumes/${encodeURIComponent(name)}/export`, { method: 'POST' });
  const link = document.createElement('a');
  link.href = url;
  link.download = '';
  document.body.append(link);
  link.click();
  link.remove();
}
export const downloadConfig = () => downloadFile('/kubeconfig', 'naru-kubeconfig.yaml');
export async function openExternal(url) {
  if (!url) return;
  try {
    await api('/open-external', {
      method: 'POST',
      body: { url },
    });
  } catch {
    window.open(url, '_blank', 'noopener,noreferrer');
  }
}

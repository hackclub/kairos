// Nothing here ever carries a web address, title or page content.

export const BASE = 'http://127.0.0.1:24816';
export const HOST_PERMISSION = `${BASE}/*`;
const TIMEOUT_MS = 3000;

async function request(path, init) {
  const res = await fetch(`${BASE}${path}`, { ...init, signal: AbortSignal.timeout(TIMEOUT_MS) });
  if (!res.ok) throw Object.assign(new Error(`kairos api ${res.status}`), { status: res.status });
  return res.json();
}

export async function sendTab({ browser, kind, port, path }) {
  const body = { browser, kind };
  if (kind === 'local') body.port = port;
  if (kind === 'file') body.path = path;
  try {
    return await post(body);
  } catch (e) {
    // A Kairos from before file pages. The tab shown before must not stand in for this one.
    if (kind === 'file' && e.status === 400) return post({ browser, kind: 'other' });
    throw e;
  }
}

function post(body) {
  return request('/v1/browser/tab', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  });
}

export function fetchStatus() {
  return request('/v1/status');
}

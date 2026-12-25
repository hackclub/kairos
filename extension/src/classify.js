// Only the returned `{kind, port?, path?}` is ever sent, and only to Kairos on this computer. `path` is a web page file's.

const DEFAULT_PORT = { 'http:': 80, 'https:': 443 };

function isLocalHost(hostname) {
  return (
    hostname === 'localhost' ||
    hostname.endsWith('.localhost') ||
    hostname === '[::1]' ||
    hostname === '0.0.0.0' ||
    /^127(\.\d{1,3}){3}$/.test(hostname)
  );
}

// A page on another computer's share says nothing about a project here.
function filePath(url) {
  if (url.hostname || !/\.x?html?$/i.test(url.pathname)) return null;
  try {
    const path = decodeURIComponent(url.pathname);
    return /^\/[a-z]:\//i.test(path) ? path.slice(1) : path;
  } catch {
    return null;
  }
}

export function classify(rawUrl) {
  let url;
  try {
    url = new URL(rawUrl);
  } catch {
    return { kind: 'other' };
  }
  if (url.protocol === 'file:') {
    const path = filePath(url);
    return path ? { kind: 'file', path } : { kind: 'other' };
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return { kind: 'other' };
  if (!isLocalHost(url.hostname.toLowerCase())) return { kind: 'other' };
  const port = url.port ? Number(url.port) : DEFAULT_PORT[url.protocol];
  return { kind: 'local', port };
}

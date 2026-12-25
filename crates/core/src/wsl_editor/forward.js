// The WakaTime plugin in this distro sends here, and kairos.exe takes each request to Kairos on Windows. WSL's
// localhost isn't Windows', and this way nothing listens on the network.
const fs = require('fs');
const http = require('http');
const { execFile } = require('child_process');

const [kairos, token] = process.argv.slice(2);
const pidFile = `${__dirname}/forward.pid`;
try {
  const pid = Number(fs.readFileSync(pidFile, 'utf8'));
  if (pid !== process.pid && fs.readFileSync(`/proc/${pid}/cmdline`, 'utf8').includes('forward.js')) process.exit(0);
} catch {}
fs.writeFileSync(pidFile, String(process.pid));

const ROUTE = /^\/([^/]+)\/([^/]+)(\/wakatime\/v1\/users\/current\/(?:heartbeats(?:\.bulk)?|statusbar\/today))(?:\?.*)?$/;
const MAX_BODY = 8 << 20;

const server = http.createServer((req, res) => {
  const answer = (status, body) => {
    res.writeHead(status, { 'content-type': 'application/json' });
    res.end(body);
  };
  const route = ROUTE.exec(req.url);
  if (!route || route[1] !== token || req.headers.origin !== undefined) return answer(404, '{}');
  const chunks = [];
  let size = 0;
  req.on('data', (chunk) => {
    size += chunk.length;
    if (size <= MAX_BODY) chunks.push(chunk);
  });
  req.on('end', () => {
    if (size > MAX_BODY) return answer(413, '{}');
    const header = (name) => req.headers[name] || '';
    const args = ['wsl-relay', req.method, route[3], route[2], header('user-agent'), header('x-machine-name'), header('timezone')];
    // Any failure is being offline to wakatime-cli, which keeps the heartbeats and sends them again.
    const child = execFile(kairos, args, { timeout: 30000, maxBuffer: 4 << 20 }, (error, out) => {
      const end = out.indexOf('\n');
      const status = Number(out.slice(0, end));
      if (error || end < 0 || !(status >= 100 && status < 600)) return answer(503, '{}');
      answer(status, out.slice(end + 1));
    });
    child.stdin.on('error', () => {});
    child.stdin.end(Buffer.concat(chunks));
  });
});

// Distros share one localhost, so another one's forwarder may have the port. It serves this distro too, and this one
// takes over when it stops.
const listen = () => server.listen(@PORT@, '127.0.0.1');
server.on('error', () => setTimeout(listen, 5000));
listen();

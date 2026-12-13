// A local stand-in for Cloudflare: public/ as static assets, /api and /fw through the Worker.
// The test files are served under /test/ (the fake board for the browser test).
//
//   node test/server.mjs [port]     serve on localhost with the real GitHub behind the Worker
import http from 'node:http';
import fs from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import worker from '../worker/index.js';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, '..');
const TYPES = { '.html': 'text/html; charset=utf-8', '.js': 'text/javascript', '.mjs': 'text/javascript', '.css': 'text/css', '.svg': 'image/svg+xml', '.json': 'application/json' };

async function staticFile(pathname) {
  let rel = decodeURIComponent(pathname);
  let base = path.join(ROOT, 'public');
  if (rel.startsWith('/test/')) { base = HERE; rel = rel.slice(5); }
  if (rel.startsWith('/public/')) rel = rel.slice(7);
  if (rel.endsWith('/')) rel += 'index.html';
  const file = path.resolve(base, '.' + rel);
  if (!file.startsWith(base + path.sep)) return new Response('not found', { status: 404 });
  try {
    const body = await fs.readFile(file);
    return new Response(body, { headers: { 'content-type': TYPES[path.extname(file)] || 'application/octet-stream', 'cache-control': 'no-store' } });
  } catch {
    return new Response('not found', { status: 404 });
  }
}

/** Starts the server; returns {url, close}. */
export async function serve(port = 0) {
  const env = { ASSETS: { fetch: (req) => staticFile(new URL(req.url).pathname) } };
  const server = http.createServer(async (req, res) => {
    const request = new Request(`http://${req.headers.host}${req.url}`, { method: req.method });
    const pending = [];
    const response = await worker.fetch(request, env, { waitUntil: (p) => pending.push(p) });
    res.writeHead(response.status, Object.fromEntries(response.headers));
    if (req.method === 'HEAD' || !response.body) return res.end();
    for await (const chunk of response.body) res.write(chunk);
    res.end();
  });
  await new Promise((r) => server.listen(port, '127.0.0.1', r));
  return { url: `http://127.0.0.1:${server.address().port}`, close: () => new Promise((r) => server.close(r)) };
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const s = await serve(Number(process.argv[2]) || 8788);
  console.log(s.url);
}

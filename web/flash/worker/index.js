// flash.microstation.ai: the static page (public/) plus two same-origin endpoints, because a
// browser cannot fetch GitHub release assets itself (no CORS on their redirect):
//
//   GET /api/releases        the releases with their images: `releases.json` of the rolling
//                            release `rc`, which the CI writes (tools/ci/publish.py index)
//   GET /fw/<tag>/<asset>    one release asset, streamed: only checksums.txt and the boards'
//                            full images of that tag (releases.js allowedAsset); nothing else
import { CHECKSUMS, REPO, TAG_RE, allowedAsset } from '../public/js/releases.js';

const DOWNLOAD = `https://github.com/${REPO}/releases/download`;
const RELEASES_TTL = 300; // s: a new release shows within five minutes
const LAST_GOOD_TTL = 7 * 86400; // s: served when GitHub fails
const IMAGE_TTL = 3600; // s: the images of a version tag do not change
const CHECKSUMS_TTL = 60; // s: a candidate's list grows when it gets more boards
const UA = 'microstation-flash';

export default {
  async fetch(request, env, ctx) {
    const url = new URL(request.url);
    if (url.pathname === '/api/releases' || url.pathname.startsWith('/fw/')) {
      if (request.method !== 'GET' && request.method !== 'HEAD') {
        return text(405, 'method not allowed', { allow: 'GET, HEAD' });
      }
      if (url.pathname === '/api/releases') return releases(url, ctx);
      return asset(url, ctx);
    }
    return env.ASSETS.fetch(request);
  },
};

/** /fw/<tag>/<asset> → the upstream URL, or null when it is not on the allow-list. */
export function assetUpstream(pathname) {
  const m = /^\/fw\/([^/]+)\/([^/]+)$/.exec(pathname);
  if (!m) return null;
  const [, tag, name] = m;
  if (!TAG_RE.test(tag) || !allowedAsset(tag, name)) return null;
  return `${DOWNLOAD}/${tag}/${name}`;
}

async function releases(url, ctx) {
  const cache = typeof caches !== 'undefined' ? caches.default : null;
  const key = new Request(`${url.origin}/api/releases`);
  const lastGoodKey = new Request(`${url.origin}/api/releases?last-good`);
  if (cache) {
    const hit = await cache.match(key);
    if (hit) return forBrowser(hit);
  }
  let upstream;
  try {
    upstream = await fetch(`${DOWNLOAD}/rc/releases.json`, { headers: { 'user-agent': UA }, redirect: 'follow' });
  } catch {
    upstream = null;
  }
  if (!upstream || !upstream.ok) {
    const stale = cache && (await cache.match(lastGoodKey));
    if (stale) return forBrowser(stale);
    return text(502, `GitHub answered ${upstream ? upstream.status : 'nothing'}`);
  }
  const body = await upstream.text();
  const fresh = json(body, RELEASES_TTL);
  if (cache) {
    ctx.waitUntil(Promise.all([cache.put(key, fresh.clone()), cache.put(lastGoodKey, json(body, LAST_GOOD_TTL))]));
  }
  return forBrowser(fresh);
}

// The list is cached here, at the edge; the browser asks every time. (A max-age the browser sees
// is raised by the zone's Browser Cache TTL, hours by default, and a page then misses new
// releases.)
function forBrowser(r) {
  const out = new Response(r.body, r);
  out.headers.set('cache-control', 'no-cache');
  return out;
}

async function asset(url, ctx) {
  const upstreamUrl = assetUpstream(url.pathname);
  if (!upstreamUrl) return text(404, 'not found');
  const cache = typeof caches !== 'undefined' ? caches.default : null;
  const key = new Request(`${url.origin}${url.pathname}`);
  if (cache) {
    const hit = await cache.match(key);
    if (hit) return hit;
  }
  const upstream = await fetch(upstreamUrl, { headers: { 'user-agent': UA }, redirect: 'follow' });
  if (!upstream.ok) return text(upstream.status === 404 ? 404 : 502, `GitHub answered ${upstream.status}`);
  const checksums = upstreamUrl.endsWith(CHECKSUMS);
  const headers = {
    'content-type': checksums ? 'text/plain; charset=utf-8' : 'application/octet-stream',
    'cache-control': `public, max-age=${checksums ? CHECKSUMS_TTL : IMAGE_TTL}`,
    'x-content-type-options': 'nosniff',
  };
  const length = upstream.headers.get('content-length');
  if (length) headers['content-length'] = length;
  if (!cache || !upstream.body) return new Response(upstream.body, { headers });
  const [a, b] = upstream.body.tee();
  ctx.waitUntil(cache.put(key, new Response(b, { headers })));
  return new Response(a, { headers });
}

function json(body, ttl) {
  return new Response(body, {
    headers: { 'content-type': 'application/json; charset=utf-8', 'cache-control': `public, max-age=${ttl}` },
  });
}

function text(status, body, extra = {}) {
  return new Response(body + '\n', { status, headers: { 'content-type': 'text/plain; charset=utf-8', ...extra } });
}

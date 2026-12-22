// Releases: which GitHub releases are versions, their order, and the asset names the flasher
// uses. Shared by the page and the Worker (worker/index.js).
import { BOARDS } from './boards.js';

export const REPO = 'exa-pub/microstation';

// vX.Y.Z or vX.Y.Z-rc.N; the rolling pre-release `rc` is not a version
export const TAG_RE = /^v(0|[1-9]\d{0,3})\.(0|[1-9]\d{0,3})\.(0|[1-9]\d{0,3})(?:-rc\.([1-9]\d{0,3}))?$/;

/** `v0.2.0-rc.3` → {major, minor, patch, rc, text: '0.2.0-rc.3'}; null if not a version tag. */
export function parseTag(tag) {
  const m = TAG_RE.exec(String(tag));
  if (!m) return null;
  return { major: +m[1], minor: +m[2], patch: +m[3], rc: m[4] ? +m[4] : null, text: tag.slice(1) };
}

/** Semver order: 0.1.0 < 0.2.0-rc.1 < 0.2.0-rc.10 < 0.2.0. */
export function compareVersions(a, b) {
  return a.major - b.major || a.minor - b.minor || a.patch - b.patch
    || (a.rc === b.rc ? 0 : a.rc === null ? 1 : b.rc === null ? -1 : a.rc - b.rc);
}

export function fullImageName(boardId, version) {
  return `${boardId}-${version}-full.bin`;
}

export const CHECKSUMS = 'checksums.txt';

/** The boards with an image in one of the releases. */
export function boardsWithImages(releases, options) {
  return BOARDS.filter((b) => releasesForBoard(releases, b.id, options).length);
}

/** Is `asset` a file the flasher may fetch from release `tag`? (the Worker's allow-list) */
export function allowedAsset(tag, asset) {
  const v = parseTag(tag);
  if (!v) return false;
  if (asset === CHECKSUMS) return true;
  return BOARDS.some((b) => asset === fullImageName(b.id, v.text));
}

/**
 * The list of releases → versions, newest first: [{tag, version, candidate, date, notes, assets}].
 * Tags that are not versions are left out; `assets` maps names to sizes.
 */
export function parseReleases(json) {
  if (!Array.isArray(json)) return [];
  const out = [];
  for (const r of json) {
    if (!r) continue;
    const version = parseTag(r.tag_name);
    if (!version) continue;
    const assets = new Map();
    for (const a of Array.isArray(r.assets) ? r.assets : []) {
      if (a && typeof a.name === 'string') assets.set(a.name, Number(a.size) || 0);
    }
    out.push({
      tag: r.tag_name,
      version,
      candidate: version.rc !== null || !!r.prerelease,
      date: r.published_at || null,
      notes: `https://github.com/${REPO}/releases/tag/${r.tag_name}`,
      assets,
    });
  }
  return out.sort((a, b) => compareVersions(b.version, a.version));
}

/** The releases with a full image of this board (and checksums), stable ones only unless asked. */
export function releasesForBoard(releases, boardId, { candidates = false } = {}) {
  return releases.filter((r) => (candidates || !r.candidate)
    && r.assets.has(fullImageName(boardId, r.version.text)) && r.assets.has(CHECKSUMS));
}

/** The release to offer first: the newest stable one, else the newest. */
export function defaultRelease(list) {
  return list.find((r) => !r.candidate) || list[0] || null;
}

/** `checksums.txt` (sha256sum output) → Map name → lowercase hex. */
export function parseChecksums(text) {
  const out = new Map();
  for (const line of String(text).split('\n')) {
    const m = /^([0-9a-fA-F]{64}) [ *]?(\S.*?)\s*$/.exec(line);
    if (m) out.set(m[2], m[1].toLowerCase());
  }
  return out;
}

// Releases: which GitHub releases are versions, their order, and the asset names the flasher
// uses. Shared by the page and the Worker (worker/index.js).
import { BOARDS } from './boards.js';
import { APP_AT } from './image.js';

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

export const CHECKSUMS = 'checksums.txt';

// What an install takes from a release: the update package of the image that the board shares with
// others, and the bootloader with the partition table for its flash size.
const packageName = (image, version) => `${image}-${version}.gbfw`;
const bootName = (image, version, flashMb) => `${image}-${version}-boot-${flashMb}mb.bin`;
// v0.5.0 and older, and the first candidates of v0.6.0, have an image per board, merged.
const fullImageName = (boardId, version) => `${boardId}-${version}-full.bin`;

const sectors = (n) => Math.ceil(n / 4096) * 4096;

/**
 * The files of a release to install on a board: {package, boot, bytes}, {full, bytes} of a release
 * from before the shared images, null if the release has nothing for the board. `bytes`: how much is
 * written from the start of the flash, to the end of a sector.
 */
export function filesFor(release, board) {
  const { images, assets, version: { text } } = release;
  if (!assets.has(CHECKSUMS)) return null;
  if (!images) {
    const full = fullImageName(board.id, text);
    return assets.has(full) ? { full, bytes: sectors(assets.get(full)) } : null;
  }
  const image = Object.keys(images).find((i) => images[i].includes(board.id));
  const files = { package: packageName(image, text), boot: bootName(image, text, board.flashMb) };
  if (!image || !assets.has(files.package) || !assets.has(files.boot)) return null;
  return { ...files, bytes: sectors(APP_AT + assets.get(files.package)) };
}

/** Where a release keeps the board's settings on the flash. */
export function settingsOf(release, board) {
  // (8 MB boards got another partition table with their shared image)
  return release && !release.images && board.flashMb === 8 ? 0x760000 : board.settingsAt;
}

/** The boards with an image in one of the releases. */
export function boardsWithImages(releases, options) {
  return BOARDS.filter((b) => releasesForBoard(releases, b, options).length);
}

/** Is `asset` a file the flasher may fetch from release `tag`? (the Worker's allow-list) */
export function allowedAsset(tag, asset) {
  const v = parseTag(tag);
  if (!v) return false;
  if (asset === CHECKSUMS) return true;
  return BOARDS.some((b) => asset === packageName(b.image, v.text) || asset === bootName(b.image, v.text, b.flashMb)
    || asset === fullImageName(b.id, v.text));
}

/** Does the station find its updates? Before the shared images only the first two boards still do. */
export function updatesItself(release, board) {
  return !!release.images || ['core2-v13', 'epaper-1in54-v2'].includes(board.id);
}

/**
 * The list of releases → versions, newest first: [{tag, version, candidate, date, notes, assets,
 * images}]. Tags that are not versions are left out; `assets` maps names to sizes, `images` the
 * images to their boards' ids (null: a release with an image per board).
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
      images: r.images || null,
    });
  }
  return out.sort((a, b) => compareVersions(b.version, a.version));
}

/** The releases with the files for this board, stable ones only unless asked. */
export function releasesForBoard(releases, board, { candidates = false } = {}) {
  return releases.filter((r) => (candidates || !r.candidate) && filesFor(r, board));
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

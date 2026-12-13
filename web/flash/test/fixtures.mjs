// Test data: merged images, flash contents and a GitHub release list, shaped like the real ones
// (partition tables of firmware/partitions*.csv, an application descriptor at 0x20 of each app).
import { CHIPS, FakeDevice, FakePort, FakeSerial } from './fake-esp.mjs';
export { FakeSerial };
import { crc32le } from '../public/js/image.js';

export const LAYOUT = {
  'core2-v13': { chip: 'esp32', chipId: 0, boot: 0x1000, slots: [0x20000, 0x420000], slot: 0x400000, kv: 0x820000 },
  'epaper-1in54-v2': { chip: 'esp32s3', chipId: 9, boot: 0x0, slots: [0x20000, 0x3c0000], slot: 0x3a0000, kv: 0x760000 },
};

function partitionTable(l) {
  const rows = [
    ['nvs', 1, 2, 0x9000, 0x6000], ['otadata', 1, 0, 0xf000, 0x2000], ['phy_init', 1, 1, 0x11000, 0x1000],
    ['ota_0', 0, 0x10, l.slots[0], l.slot], ['ota_1', 0, 0x11, l.slots[1], l.slot],
    ['kv', 0x40, 0, l.kv, 0x20000], ['crash', 0x40, 1, l.kv + 0x20000, 0x10000],
  ];
  const t = new Uint8Array(0xc00).fill(0xff);
  rows.forEach(([label, type, sub, off, size], i) => {
    const e = new Uint8Array(32);
    const v = new DataView(e.buffer);
    e.set([0xaa, 0x50, type, sub]);
    v.setUint32(4, off, true);
    v.setUint32(8, size, true);
    e.set(new TextEncoder().encode(label), 12);
    t.set(e, i * 32);
  });
  return t;
}

function header(chipId) {
  const h = new Uint8Array(24);
  h.set([0xe9, 1, 2, 0x40]);
  h[12] = chipId;
  return h;
}

/** An application image: header, descriptor with this version, then `size` bytes of filler. */
export function appImage(chipId, version, size = 64 * 1024) {
  const a = new Uint8Array(0x120 + size);
  a.set(header(chipId));
  const d = new DataView(a.buffer);
  d.setUint32(0x20, 0xabcd5432, true);
  const put = (off, text) => a.set(new TextEncoder().encode(text), 0x20 + off);
  put(16, version);
  put(48, 'station-fw');
  put(80, '12:00:00');
  put(96, '2026-12-13');
  let x = (0x9e3779b9 ^ version.length) >>> 0; // xorshift32: filler that does not compress
  for (let i = 0x120; i < a.length; i++) { x ^= x << 13; x >>>= 0; x ^= x >>> 17; x ^= x << 5; x >>>= 0; a[i] = x & 0xff; }
  return a;
}

/** A merged image as release.sh makes it: bootloader, partition table, gap (0xFF), app. */
export function mergedImage(boardId, version, appSize) {
  const l = LAYOUT[boardId];
  const app = appImage(l.chipId, version, appSize);
  const img = new Uint8Array(l.slots[0] + app.length).fill(0xff);
  img.set(header(l.chipId), l.boot);
  img.set(partitionTable(l), 0x8000);
  img.set(app, l.slots[0]);
  return img;
}

export function otadataEntry(seq) {
  const e = new Uint8Array(32).fill(0xff);
  const v = new DataView(e.buffer);
  v.setUint32(0, seq, true);
  v.setUint32(24, 2, true); // VALID
  v.setUint32(28, crc32le(0xffffffff, e.subarray(0, 4)), true);
  return e;
}

export const KV_MARK = new TextEncoder().encode('wifi=Guest session=fake');

/**
 * A board's flash with MicroStation `old` in ota_0, `installed` in ota_1 (selected by otadata)
 * and saved settings in kv.
 */
export function stationFlash(boardId, { old = '0.0.5', installed = '0.1.0' } = {}) {
  const l = LAYOUT[boardId];
  const flash = new Uint8Array(CHIPS[l.chip].flashBytes).fill(0xff);
  flash.set(mergedImage(boardId, old, 4096));
  if (installed) {
    flash.set(appImage(l.chipId, installed, 4096), l.slots[1]);
    flash.set(otadataEntry(2), 0xf000);
  }
  flash.set(KV_MARK, l.kv);
  return flash;
}

/**
 * A FakePort with a station behind it: {board, busy, silent, blockDelay, installed, inRom,
 * loseReadBytes, macOpen, reenumerate, stallInApp, bursty}; with `serial` (a FakeSerial) the port is registered there.
 */
export function createFakePort(cfg, serial = null) {
  const device = new FakeDevice({
    chip: LAYOUT[cfg.board].chip,
    flash: stationFlash(cfg.board, cfg),
    silent: cfg.silent,
    blockDelay: cfg.blockDelay || 0,
  });
  if (cfg.pauseAtBlock) device.pauseAtBlock = cfg.pauseAtBlock;
  if (cfg.inRom) device.mode = 'rom'; // BOOT held while plugging in
  if (cfg.loseReadBytes) device.loseReadBytes = cfg.loseReadBytes;
  const port = new FakePort(device, { busy: cfg.busy, macOpen: cfg.macOpen, reenumerate: cfg.reenumerate, stallInApp: cfg.stallInApp, bursty: cfg.bursty, serial });
  if (serial) serial.add(port);
  return port;
}

const BOTH = ['core2-v13', 'epaper-1in54-v2'];

/** The releases as they are on GitHub: tag → [boards with a full image]. */
export const REAL_PLAN = { 'v0.2.0-rc.2': BOTH, 'v0.2.0-rc.1': BOTH, 'v0.1.1': BOTH, 'v0.1.0': BOTH, rc: BOTH };

const DATES = {
  'v0.2.0-rc.2': '2026-12-13T21:41:54Z', 'v0.2.0-rc.1': '2026-12-13T20:56:19Z', 'v0.1.1': '2026-12-13T20:15:51Z',
  'v0.1.0': '2026-12-13T19:57:38Z', 'v0.0.9': '2026-12-01T09:00:00Z', rc: '2026-12-13T21:42:30Z', 'v0.3.0': '2026-12-14T10:00:00Z',
};

/**
 * GitHub's answer for the repository's releases (the fields the Worker reads, plus noise): every
 * tag of the assets, the rolling pre-release `rc` among them, and a draft.
 */
export function githubReleases(assets) {
  const tags = [...new Set(Object.keys(assets).map((k) => k.split('/')[0]))];
  const rel = (tag, extra = {}) => ({
    tag_name: tag, name: tag, draft: false, prerelease: tag === 'rc' || tag.includes('-rc.'), published_at: DATES[tag],
    html_url: `https://github.com/x/${tag}`, body: 'notes', author: { login: 'ci' },
    assets: Object.keys(assets).filter((k) => k.startsWith(tag + '/')).map((k) => ({ name: k.slice(tag.length + 1), size: assets[k].length, browser_download_url: 'https://example.invalid/' })),
    ...extra,
  });
  return [rel('v0.3.0', { draft: true }), ...tags.map((t) => rel(t))]
    .sort((a, b) => (a.published_at < b.published_at ? 1 : -1));
}

/** Release assets by "tag/name": full images (the e-paper one a little smaller) and checksums.txt. */
export async function releaseAssets(plan = REAL_PLAN) {
  const out = {};
  for (const [tag, boards] of Object.entries(plan)) {
    const version = tag === 'rc' ? '0.2.0-rc.2' : tag.slice(1);
    const lines = [];
    for (const b of boards) {
      const name = `${b}-${version}-full.bin`;
      const img = mergedImage(b, version, (b === 'core2-v13' ? 164 : 150) * 1024);
      out[`${tag}/${name}`] = img;
      const d = new Uint8Array(await crypto.subtle.digest('SHA-256', img));
      lines.push(`${Array.from(d, (x) => x.toString(16).padStart(2, '0')).join('')}  ${name}`);
    }
    out[`${tag}/checksums.txt`] = new TextEncoder().encode(lines.join('\n') + '\n');
    out[`${tag}/${boards[0]}-${version}.elf`] = new Uint8Array(10);
  }
  return out;
}

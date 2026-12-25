// Test data: release files, flash contents and a GitHub release list, shaped like the real ones
// (partition tables of firmware/partitions*.csv, an application descriptor at 0x20 of each app).
import { FakeDevice, FakePort, FakeSerial } from './fake-esp.mjs';
export { FakeSerial };
import { BOARDS } from '../public/js/boards.js';
import { crc32le } from '../public/js/image.js';

// firmware/partitions.csv, partitions-8mb.csv, partitions-8mb-v2.csv and partitions-p4.csv
const TABLES = {
  0x820000: { slots: [0x20000, 0x420000], slot: 0x400000 },
  0x760000: { slots: [0x20000, 0x3c0000], slot: 0x3a0000 },
  0x7a0000: { slots: [0x20000, 0x3e0000], slot: 0x3c0000 },
  0xc20000: { slots: [0x20000, 0x620000], slot: 0x600000 },
};
const CHIP = { esp32: { chipId: 0, boot: 0x1000 }, esp32s3: { chipId: 9, boot: 0x0 }, esp32p4: { chipId: 18, boot: 0x2000 } };

const layout = (b, kv) => ({ chip: b.soc, ...CHIP[b.soc], ...TABLES[kv], kv, flashBytes: b.flashBytes });
/** Board id → its chip, flash and layout. */
export const LAYOUT = Object.fromEntries(BOARDS.map((b) => [b.id, layout(b, b.settingsAt)]));
/** The same in the releases with an image per board: 8 MB boards had another partition table. */
export const OLD_LAYOUT = Object.fromEntries(BOARDS.map((b) => [b.id, layout(b, b.flashMb === 8 ? 0x760000 : b.settingsAt)]));
/** The shared images → their boards. */
export const IMAGES = {};
for (const b of BOARDS) (IMAGES[b.image] ||= []).push(b.id);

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

/** A merged image as espflash makes it: bootloader, partition table, gap (0xFF), app. */
export function fullImage(boardId, version, appSize, l = LAYOUT[boardId]) {
  const app = appImage(l.chipId, version, appSize);
  const img = new Uint8Array(l.slots[0] + app.length).fill(0xff);
  img.set(header(l.chipId), l.boot);
  img.set(partitionTable(l), 0x8000);
  img.set(app, l.slots[0]);
  return img;
}

/** An image's update package (crates/fwupdate/src/package.rs): header, list of boards, application. */
export function updatePackage(chipId, version, appSize, boards = ['sticks3']) {
  const app = appImage(chipId, version, appSize);
  const ids = new TextEncoder().encode(boards.join(' '));
  const out = new Uint8Array(128 + 4 + ids.length + app.length);
  out.set(new TextEncoder().encode('GBFW'));
  const v = new DataView(out.buffer);
  v.setUint32(12, 4 + ids.length, true);
  v.setUint32(40, app.length, true);
  v.setUint16(128, 1, true);
  v.setUint16(130, ids.length, true);
  out.set(ids, 132);
  out.set(app, 132 + ids.length);
  return out;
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
 * and saved settings in kv; `kvAt`: with the partition table that has its settings there.
 */
export function stationFlash(boardId, { old = '0.0.5', installed = '0.1.0', kvAt = null } = {}) {
  const l = kvAt === null ? LAYOUT[boardId] : { ...LAYOUT[boardId], ...TABLES[kvAt], kv: kvAt };
  const flash = new Uint8Array(l.flashBytes).fill(0xff);
  flash.set(fullImage(boardId, old, 4096, l));
  if (installed) {
    flash.set(appImage(l.chipId, installed, 4096), l.slots[1]);
    flash.set(otadataEntry(2), 0xf000);
  }
  flash.set(KV_MARK, l.kv);
  return flash;
}

/**
 * A FakePort with a station behind it: {board, busy, silent, blockDelay, installed, inRom,
 * loseReadBytes, macOpen, reenumerate, kvAt, stallInApp, bursty, revision, idSector: bytes left
 * where the board's id is, flashMb: an empty flash of this size}; with `serial` (a FakeSerial) the
 * port is registered there.
 */
export function createFakePort(cfg, serial = null) {
  const device = new FakeDevice({
    chip: LAYOUT[cfg.board].chip,
    flash: cfg.flashMb ? new Uint8Array(cfg.flashMb << 20).fill(0xff) : stationFlash(cfg.board, cfg),
    silent: cfg.silent,
    blockDelay: cfg.blockDelay || 0,
    revision: cfg.revision ?? null,
  });
  if (cfg.idSector) device.flash.set(cfg.idSector, 0x12000);
  if (cfg.pauseAtBlock) device.pauseAtBlock = cfg.pauseAtBlock;
  if (cfg.inRom) device.mode = 'rom'; // BOOT held while plugging in
  if (cfg.loseReadBytes) device.loseReadBytes = cfg.loseReadBytes;
  const port = new FakePort(device, { busy: cfg.busy, macOpen: cfg.macOpen, reenumerate: cfg.reenumerate, stallInApp: cfg.stallInApp, bursty: cfg.bursty, serial });
  if (serial) serial.add(port);
  return port;
}

const BOTH = ['core2-v13', 'epaper-1in54-v2'];
export const ALL = BOARDS.map((b) => b.id);

/** Releases with an image per board, first for two boards: tag → [boards with a full image]. */
export const TWO_PLAN = { 'v0.2.0-rc.2': BOTH, 'v0.2.0-rc.1': BOTH, 'v0.1.1': BOTH, 'v0.1.0': BOTH };
/** Then a candidate with the shared images, and at last a stable release. */
export const CANDIDATE_PLAN = { ...TWO_PLAN, 'v0.2.0-rc.2': IMAGES };
export const ALL_PLAN = { ...CANDIDATE_PLAN, 'v0.2.0': IMAGES };
/** A stable release with an image for every board (v0.5.0) below a candidate with shared ones. */
export const OLD_ALL_PLAN = { 'v0.2.0-rc.2': IMAGES, 'v0.1.1': ALL, 'v0.1.0': BOTH };

const DATES = {
  'v0.2.0': '2026-12-14T08:12:00Z', 'v0.2.0-rc.2': '2026-12-13T21:41:54Z', 'v0.2.0-rc.1': '2026-12-13T20:56:19Z',
  'v0.1.1': '2026-12-13T20:15:51Z', 'v0.1.0': '2026-12-13T19:57:38Z', 'v0.0.9': '2026-12-01T09:00:00Z',
};

/** `releases.json` of the rolling release `rc`, as tools/ci/publish.py writes it. */
export function releasesIndex(assets) {
  const tags = [...new Set(Object.keys(assets).map((k) => k.split('/')[0]))];
  return tags.map((tag) => ({
    tag_name: tag, prerelease: tag.includes('-rc.'), published_at: DATES[tag],
    ...(Object.keys(assets).some((k) => k.startsWith(tag + '/') && k.endsWith('.gbfw')) ? { images: IMAGES } : {}),
    assets: Object.keys(assets).filter((k) => k.startsWith(tag + '/')).map((k) => ({ name: k.slice(tag.length + 1), size: assets[k].length })),
  }));
}

/** Release assets by "tag/name": the files of the plan (each image of another size) and checksums.txt. */
export async function releaseAssets(plan = TWO_PLAN) {
  const out = {};
  for (const [tag, boards] of Object.entries(plan)) {
    const version = tag.slice(1);
    const files = {};
    if (boards === IMAGES) {
      for (const [i, [image, ids]] of Object.entries(IMAGES).entries()) {
        files[`${image}-${version}.gbfw`] = updatePackage(LAYOUT[ids[0]].chipId, version, (120 + 14 * i) * 1024, ids);
        for (const b of BOARDS.filter((x) => x.image === image)) {
          files[`${image}-${version}-boot-${b.flashMb}mb.bin`] ||= fullImage(b.id, version, 0).slice(0, 0x9000);
        }
      }
    } else {
      for (const [i, b] of boards.entries()) files[`${b}-${version}-full.bin`] = fullImage(b, version, (i < 2 ? 164 - 14 * i : 8 + (i % 8)) * 1024, OLD_LAYOUT[b]);
    }
    const lines = [];
    for (const [name, bytes] of Object.entries(files)) {
      out[`${tag}/${name}`] = bytes;
      const d = new Uint8Array(await crypto.subtle.digest('SHA-256', bytes));
      lines.push(`${Array.from(d, (x) => x.toString(16).padStart(2, '0')).join('')}  ${name}`);
    }
    out[`${tag}/checksums.txt`] = new TextEncoder().encode(lines.join('\n') + '\n');
  }
  return out;
}

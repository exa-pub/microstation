// Unit tests (node --test): releases and versions, board detection, the Worker's allow-list and
// endpoints, flash parsing, and the flasher against the fake board.
import test from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { BOARDS, boardById, boardsLike, isUsbJtag, mismatch, recognise, searchBoards, usbFilters, usbName } from '../public/js/boards.js';
import {
  allowedAsset, boardsWithImages, compareVersions, defaultRelease, filesFor, parseChecksums, parseReleases, parseTag, releasesForBoard, settingsOf, updatesItself,
} from '../public/js/releases.js';
import {
  activeSlot, boardRecord, bootLayout, checkMergedImage, crc32le, maskMac, maskMacs, parseAppDesc, mergedImage, parsePartitions, settingsAt,
} from '../public/js/image.js';
import { md5Hex } from '../public/js/md5.js';
import { FlashError, Station } from '../public/js/flasher.js';
import worker, { assetUpstream } from '../worker/index.js';
import {
  ALL_PLAN, CANDIDATE_PLAN, IMAGES, KV_MARK, LAYOUT, OLD_ALL_PLAN, FakeSerial, TWO_PLAN, appImage, createFakePort, fullImage, otadataEntry, releaseAssets, releasesIndex, updatePackage,
} from './fixtures.mjs';

const quiet = () => {};

// ---- versions and releases

test('version tags: only vX.Y.Z and vX.Y.Z-rc.N', () => {
  assert.deepEqual(parseTag('v0.2.0-rc.3'), { major: 0, minor: 2, patch: 0, rc: 3, text: '0.2.0-rc.3' });
  assert.equal(parseTag('v1.10.0').minor, 10);
  for (const bad of ['rc', 'v1.2', '1.2.3', 'v1.2.3-rc', 'v1.2.3-rc.0', 'v01.2.3', 'v1.2.3-beta.1', 'v1.2.3-g1a2b3c4', 'v1.2.3/../x']) {
    assert.equal(parseTag(bad), null, bad);
  }
});

test('version order: candidates before their release, numerically', () => {
  const tags = ['v0.2.0', 'v0.1.0', 'v0.2.0-rc.10', 'v0.10.0', 'v0.2.0-rc.2', 'v0.2.1-rc.1', 'v0.9.9'];
  const sorted = tags.map(parseTag).sort(compareVersions).map((v) => v.text);
  assert.deepEqual(sorted, ['0.1.0', '0.2.0-rc.2', '0.2.0-rc.10', '0.2.0', '0.2.1-rc.1', '0.9.9', '0.10.0']);
});

test('releases: versions only, newest first', async () => {
  const list = parseReleases([{ tag_name: 'rc', prerelease: true, assets: [] }, ...releasesIndex(await releaseAssets())]);
  assert.deepEqual(list.map((r) => r.tag), ['v0.2.0-rc.2', 'v0.2.0-rc.1', 'v0.1.1', 'v0.1.0']);
  assert.deepEqual(list.map((r) => r.candidate), [true, true, false, false]);
  // the promoted release sorts above its candidates
  const promoted = parseReleases([...releasesIndex(await releaseAssets()), { tag_name: 'v0.2.0', assets: [] }]);
  assert.equal(promoted[0].tag, 'v0.2.0');
  assert.equal(list[3].notes, 'https://github.com/exa-pub/microstation/releases/tag/v0.1.0');
  assert.deepEqual(parseReleases({ message: 'not a list' }), []);
});

test('releases of a board: full image and checksums needed; candidates only when asked', async () => {
  // (v0.0.9 has no e-paper image, v0.2.0-rc.1 none for the Core2)
  const plan = { ...TWO_PLAN, 'v0.2.0-rc.1': ['epaper-1in54-v2'], 'v0.0.9': ['core2-v13'] };
  const list = parseReleases(releasesIndex(await releaseAssets(plan)));
  assert.deepEqual(releasesForBoard(list, boardById('core2-v13')).map((r) => r.tag), ['v0.1.1', 'v0.1.0', 'v0.0.9']);
  assert.deepEqual(releasesForBoard(list, boardById('epaper-1in54-v2')).map((r) => r.tag), ['v0.1.1', 'v0.1.0']);
  assert.deepEqual(releasesForBoard(list, boardById('epaper-1in54-v2'), { candidates: true }).map((r) => r.tag), ['v0.2.0-rc.2', 'v0.2.0-rc.1', 'v0.1.1', 'v0.1.0']);
  assert.deepEqual(releasesForBoard(list, boardById('core2-v13'), { candidates: true }).map((r) => r.tag), ['v0.2.0-rc.2', 'v0.1.1', 'v0.1.0', 'v0.0.9']);
  assert.equal(defaultRelease(releasesForBoard(list, boardById('core2-v13'), { candidates: true })).tag, 'v0.1.1');
  const onlyRc = list.filter((r) => r.candidate);
  assert.equal(defaultRelease(onlyRc).tag, 'v0.2.0-rc.2');
  // a release without checksums.txt is not offered
  const noSums = parseReleases([{ tag_name: 'v1.0.0', assets: [{ name: 'core2-v13-1.0.0-full.bin', size: 1 }] }]);
  assert.deepEqual(releasesForBoard(noSums, boardById('core2-v13')), []);
});

test('what a release has for a board: its image and the boot part for its flash, or one full image', async () => {
  const names = (r, id) => { const { bytes, ...files } = filesFor(r, boardById(id)); return files; };
  const [candidate, old] = parseReleases(releasesIndex(await releaseAssets(OLD_ALL_PLAN)));
  assert.deepEqual(names(candidate, 'sticks3'), { package: 's3-compact-0.2.0-rc.2.gbfw', boot: 's3-compact-0.2.0-rc.2-boot-8mb.bin' });
  assert.deepEqual(names(candidate, 'core2-v13'), { package: 'esp32-touch-rect-0.2.0-rc.2.gbfw', boot: 'esp32-touch-rect-0.2.0-rc.2-boot-16mb.bin' });
  assert.deepEqual(names(old, 'sticks3'), { full: 'sticks3-0.1.1-full.bin' });
  // the image is the release's own answer: a board may have been in another one, or in none
  const moved = { ...candidate, images: { ...candidate.images, 's3-compact': ['sticks3'], 'p4': ['tab5-p4x', 'cores3'] } };
  assert.equal(filesFor(moved, boardById('atk-s3-box')), null);
  assert.equal(filesFor(moved, boardById('tab5-p4x')).package, 'p4-0.2.0-rc.2.gbfw');
  // the settings: only the 8 MB boards got another table with the shared images, the e-paper kept its own
  for (const b of BOARDS) {
    assert.equal(settingsOf(candidate, b), b.settingsAt, b.id);
    assert.equal(settingsOf(old, b) === settingsOf(candidate, b), b.flashMb !== 8 || b.id === 'epaper-1in54-v2', b.id);
  }
  assert.deepEqual([updatesItself(candidate, boardById('sticks3')), updatesItself(old, boardById('sticks3')), updatesItself(old, boardById('core2-v13'))], [true, false, true]);
});

test('checksums.txt: sha256sum lines, text and binary mode', () => {
  const a = 'a'.repeat(64), b = 'B'.repeat(64);
  const m = parseChecksums(`${a}  core2-v13-0.1.0-full.bin\n${b} *checksums-bin\nnot a line\n`);
  assert.equal(m.get('core2-v13-0.1.0-full.bin'), a);
  assert.equal(m.get('checksums-bin'), 'b'.repeat(64));
  assert.equal(m.size, 2);
});

// ---- boards

const device = (chipName, mb, revision = 0) => ({ chipName, flashBytes: mb << 20, revision });

test('boards: those tested on hardware first; recognised by chip and flash size, never guessed', () => {
  assert.deepEqual(BOARDS.slice(0, 2).map((b) => b.id).sort(), ['core2-v13', 'epaper-1in54-v2']);
  assert.ok(BOARDS.slice(2).every((b) => !b.hardware));
  assert.equal(recognise(device('ESP32', 16)).id, 'core2-v13');
  assert.equal(recognise(device('ESP32-S3', 8)).id, 'epaper-1in54-v2');
  // no board tested on hardware fits: the person says which one it is
  assert.ok(boardsLike(device('ESP32-S3', 16)).length > 50);
  assert.equal(recognise(device('ESP32-S3', 16)), null);
  assert.equal(recognise(device('ESP32-P4', 16, 301)), null);
  assert.deepEqual(boardsLike(device('ESP32-C3', 4)), []);
});

test('boards: chip, flash size and the P4\'s revision must match', () => {
  const s3 = boardById('cores3'), p4 = boardById('corep4x');
  assert.equal(mismatch(s3, device('ESP32-S3', 16, 2)), null);
  assert.equal(mismatch(s3, device('ESP32', 16)), 'chip');
  assert.equal(mismatch(s3, device('ESP32-S3', 8)), 'flash');
  assert.equal(mismatch(s3, device('ESP32-S3', 32)), 'flash');
  assert.equal(mismatch(s3, device('ESP32-S3', 0)), 'flash'); // not read
  assert.equal(mismatch(p4, device('ESP32-P4', 16, 300)), null);
  assert.equal(mismatch(p4, device('ESP32-P4', 16, 103)), 'revision');
  assert.equal(mismatch(p4, { ...device('ESP32-P4', 16), revision: undefined }), 'revision'); // not read
  assert.equal(mismatch(p4, device('ESP32-P4', 32, 301)), 'flash');
});

test('boards: search by name, maker, id, chip and screen', () => {
  const ids = (q) => searchBoards(BOARDS, q).map((b) => b.id);
  assert.ok(ids('cores3').includes('cores3-se'));
  assert.deepEqual(ids('m5stack tab5'), ['tab5-p4x']);
  assert.ok(ids('waveshare amoled 1.8').includes('amoled-1in8'));
  assert.ok(ids('ESP32-P4 1024x600').includes('p4-lcd-7b'));
  assert.equal(ids('  ').length, BOARDS.length);
  assert.deepEqual(ids('no such board'), []);
});

test('boards on offer: those with an image, in stable releases or also in candidates', async () => {
  const offered = async (plan, options) => boardsWithImages(parseReleases(releasesIndex(await releaseAssets(plan))), options).length;
  assert.equal(await offered(CANDIDATE_PLAN), 2);
  assert.equal(await offered(CANDIDATE_PLAN, { candidates: true }), BOARDS.length);
  assert.equal(await offered(ALL_PLAN), BOARDS.length);
});

test('USB: the chip\'s own port told from bridges; the chooser shows every maker of these ports', () => {
  assert.ok(isUsbJtag({ usbVendorId: 0x303a, usbProductId: 0x1001 }));
  assert.ok(!isUsbJtag({ usbVendorId: 0x1a86, usbProductId: 0x55d4 }));
  assert.equal(usbName({ usbVendorId: 0x1a86, usbProductId: 0x55d4 }), 'CH9102');
  assert.equal(usbName({ usbVendorId: 0x1a86, usbProductId: 0x7523 }), 'WCH');
  assert.equal(usbName({}), 'USB');
  assert.deepEqual(usbFilters().map((f) => f.usbVendorId), [0x303a, 0x1a86, 0x10c4, 0x0403]);
});

test('boards: the settings partition lies beyond any image (firmware/partitions*.csv)', () => {
  for (const b of BOARDS) {
    // (tools/boarddesc/src/image.rs picks the table)
    const table = b.soc === 'esp32p4' ? 'partitions-p4.csv' : b.flashMb !== 8 ? 'partitions.csv' : b.image === 's3-epaper' ? 'partitions-8mb.csv' : 'partitions-8mb-v2.csv';
    const csv = readFileSync(new URL(`../../../firmware/${table}`, import.meta.url), 'utf8');
    const rows = Object.fromEntries(csv.split('\n').filter((l) => /^\w/.test(l))
      .map((l) => l.split(',').map((x) => x.trim())).map(([name, , , off, size]) => [name, { off: Number(off), size: Number(size) }]));
    assert.equal(b.settingsAt, rows.kv.off, `${b.id}: kv`);
    // a merged image ends where ota_0 ends at most (release.sh checks it fits the slot)
    assert.ok(rows.ota_0.off + rows.ota_0.size <= rows.kv.off, `${b.id}: ota_0 ends before kv`);
    // the application is where the page puts it, and nothing is where the board's id is
    assert.equal(rows.ota_0.off, 0x20000);
    assert.ok(Object.values(rows).every((p) => p.off + p.size <= 0x12000 || p.off >= 0x13000), `${b.id}: the id's sector`);
    assert.ok(b.flashBytes >= rows.storage.off + rows.storage.size, `${b.id}: flash size`);
  }
});

// ---- the Worker

test('worker allow-list: this repository, version tags, what an install writes and checksums only', () => {
  const ok = [
    ['/fw/v0.1.0/core2-v13-0.1.0-full.bin', 'https://github.com/exa-pub/microstation/releases/download/v0.1.0/core2-v13-0.1.0-full.bin'],
    ['/fw/v0.2.0-rc.1/epaper-1in54-v2-0.2.0-rc.1-full.bin', 'https://github.com/exa-pub/microstation/releases/download/v0.2.0-rc.1/epaper-1in54-v2-0.2.0-rc.1-full.bin'],
    ['/fw/v0.5.0/corep4x-0.5.0-full.bin', 'https://github.com/exa-pub/microstation/releases/download/v0.5.0/corep4x-0.5.0-full.bin'],
    ['/fw/v0.6.0/s3-compact-0.6.0.gbfw', 'https://github.com/exa-pub/microstation/releases/download/v0.6.0/s3-compact-0.6.0.gbfw'],
    ['/fw/v0.6.0-rc.12/p4-0.6.0-rc.12-boot-32mb.bin', 'https://github.com/exa-pub/microstation/releases/download/v0.6.0-rc.12/p4-0.6.0-rc.12-boot-32mb.bin'],
    ['/fw/v0.1.0/checksums.txt', 'https://github.com/exa-pub/microstation/releases/download/v0.1.0/checksums.txt'],
  ];
  for (const [path, url] of ok) assert.equal(assetUpstream(path), url, path);
  for (const path of [
    '/fw/v0.1.0/core2-v13-0.1.1-full.bin', // another version than the tag
    '/fw/v0.1.0/core2-v13-0.1.0-app.bin', '/fw/v0.1.0/core2-v13-0.1.0.elf', '/fw/v0.1.0/core2-v13-0.1.0.gbfw',
    '/fw/v0.6.0/manifest.json', '/fw/v0.6.0/s3-compact-0.6.0.elf', '/fw/v0.6.0/s3-compact-0.6.1.gbfw', '/fw/v0.6.0/s3-watch-0.6.0.gbfw',
    '/fw/v0.6.0/s3-oled-0.6.0-boot-8mb.bin', '/fw/v0.6.0/s3-compact-0.6.0-boot-mb.bin', '/fw/v0.6.0/debug-symbols-0.6.0.zip', '/fw/v0.1.0/manifest-core2-v13.json', '/fw/rc/checksums.txt', '/fw/rc/releases.json', '/fw/v0.1.0/debug-symbols-boards-0.1.0.zip', '/fw/latest/checksums.txt',
    '/fw/v0.1.0/other-board-0.1.0-full.bin', '/fw/v0.1.0/cores3-cores3-0.1.0-full.bin', '/fw/v0.1.0/CoreS3-0.1.0-full.bin', '/fw/v0.1.0/../../x', '/fw/v0.1.0/%2e%2e%2fchecksums.txt',
    '/fw/v0.1.0/checksums.txt/x', '/fw/v0.1.0', '/fw/https:%2F%2Fevil.example%2Fx/checksums.txt',
  ]) assert.equal(assetUpstream(path), null, path);
  assert.ok(allowedAsset('v1.2.3', 'epaper-1in54-v2-1.2.3-full.bin'));
  assert.ok(!allowedAsset('v1.2.3', 'epaper-1in54-v2-1.2.3-full.bin.sig'));
});

function withFetch(fake, fn) {
  const real = globalThis.fetch;
  globalThis.fetch = fake;
  return fn().finally(() => { globalThis.fetch = real; });
}

const ctx = { waitUntil() {} };
const env = { ASSETS: { fetch: async () => new Response('asset') } };

test('worker /api/releases: the list the CI writes, never cached by the browser; 502 when GitHub fails', async () => {
  const list = releasesIndex(await releaseAssets());
  let seen;
  await withFetch(async (url, init) => { seen = { url: String(url), init }; return new Response(JSON.stringify(list)); }, async () => {
    const r = await worker.fetch(new Request('https://flash.microstation.ai/api/releases'), env, ctx);
    assert.equal(r.status, 200);
    assert.equal(r.headers.get('cache-control'), 'no-cache');
    assert.equal(r.headers.get('content-type'), 'application/json; charset=utf-8');
    assert.deepEqual(await r.json(), list);
    assert.equal(seen.url, 'https://github.com/exa-pub/microstation/releases/download/rc/releases.json');
    assert.equal(seen.init.headers['user-agent'], 'microstation-flash');
  });
  await withFetch(async () => new Response('no', { status: 503 }), async () => {
    const r = await worker.fetch(new Request('https://flash.microstation.ai/api/releases'), env, ctx);
    assert.equal(r.status, 502);
  });
});

test('worker /fw: streams allowed assets, refuses the rest without asking GitHub', async () => {
  let calls = 0;
  await withFetch(async (url) => { calls++; return new Response(new Uint8Array([1, 2, 3]), { headers: { 'content-length': '3' } }); }, async () => {
    const r = await worker.fetch(new Request('https://flash.microstation.ai/fw/v0.1.0/core2-v13-0.1.0-full.bin'), env, ctx);
    assert.equal(r.status, 200);
    assert.equal(r.headers.get('content-type'), 'application/octet-stream');
    assert.equal(r.headers.get('content-length'), '3');
    assert.equal(r.headers.get('access-control-allow-origin'), null);
    assert.deepEqual(new Uint8Array(await r.arrayBuffer()), new Uint8Array([1, 2, 3]));
    assert.equal(calls, 1);
    const no = await worker.fetch(new Request('https://flash.microstation.ai/fw/v0.1.0/core2-v13-0.1.0.elf'), env, ctx);
    assert.equal(no.status, 404);
    const post = await worker.fetch(new Request('https://flash.microstation.ai/fw/v0.1.0/checksums.txt', { method: 'POST' }), env, ctx);
    assert.equal(post.status, 405);
    assert.equal(calls, 1);
  });
  await withFetch(async () => new Response('nf', { status: 404 }), async () => {
    const r = await worker.fetch(new Request('https://flash.microstation.ai/fw/v9.9.9/checksums.txt'), env, ctx);
    assert.equal(r.status, 404);
  });
  const page = await worker.fetch(new Request('https://flash.microstation.ai/'), env, ctx);
  assert.equal(await page.text(), 'asset');
});

// ---- flash contents

test('partition table, otadata and the application descriptor', () => {
  const img = fullImage('core2-v13', '0.3.1-rc.2', 1000);
  const parts = parsePartitions(img.subarray(0x8000, 0x8c00));
  assert.deepEqual(parts.map((p) => p.label), ['nvs', 'otadata', 'phy_init', 'ota_0', 'ota_1', 'kv', 'crash']);
  const layout = bootLayout(parts);
  assert.deepEqual(layout.slots.map((p) => p.offset), [0x20000, 0x420000]);
  assert.equal(layout.otadata, 0xf000);
  assert.deepEqual(parseAppDesc(img.subarray(0x20000, 0x20120)), { version: '0.3.1-rc.2', project: 'station-fw', date: '2026-12-13' });
  assert.equal(parseAppDesc(new Uint8Array(0x120).fill(0xff)), null);
  assert.equal(settingsAt(parts), 0x820000);
  assert.equal(settingsAt([]), null);
  const blank = new Uint8Array(32).fill(0xff);
  assert.equal(activeSlot(blank, blank), 0);
  assert.equal(activeSlot(otadataEntry(1), blank), 0);
  assert.equal(activeSlot(otadataEntry(1), otadataEntry(2)), 1);
  assert.equal(activeSlot(otadataEntry(3), otadataEntry(2)), 0);
  const badCrc = otadataEntry(4);
  badCrc[28] ^= 1;
  assert.equal(activeSlot(badCrc, otadataEntry(2)), 1);
  const invalid = otadataEntry(4);
  invalid.set([3, 0, 0, 0], 24); // ESP_OTA_IMG_INVALID
  assert.equal(activeSlot(invalid, otadataEntry(2)), 1);
});

test('a shared image for a board: bootloader and table, the id, the application, erased between', () => {
  const pkg = updatePackage(9, '0.6.0', 5000, ['cores3', 'esp32-s3-box-3']);
  const boot = fullImage('cores3', '0.6.0', 0).slice(0, 0x9000);
  const img = mergedImage(boot, pkg, 'cores3');
  assert.deepEqual(img.subarray(0, 0x9000), boot);
  assert.deepEqual(img.subarray(0x20000), appImage(9, '0.6.0', 5000));
  // crates/fwupdate/src/board.rs: the mark, the id in 16 bytes, the CRC-32 of both
  const record = img.subarray(0x12000, 0x1201c);
  assert.equal(new TextDecoder().decode(record.subarray(0, 24)), 'MSBOARD1cores3' + '\0'.repeat(10));
  assert.equal(new DataView(img.buffer, 0x12018).getUint32(0, true), crc32le(0, record.subarray(0, 24)));
  assert.equal(Buffer.from(boardRecord('sticks3')).toString('hex'), '4d53424f41524431737469636b7333000000000000000000b94f6cb2'); // (tools/boarddesc/board_id.py)
  assert.ok([[0x9000, 0x12000], [0x1201c, 0x20000]].every(([a, b]) => img.subarray(a, b).every((x) => x === 0xff)));
  assert.equal(checkMergedImage(img, { CHIP_NAME: 'ESP32-S3', BOOTLOADER_FLASH_OFFSET: 0, IMAGE_CHIP_ID: 9 }), null);
  assert.equal(mergedImage(boot, pkg.subarray(1), 'cores3'), null);
  assert.equal(mergedImage(boot, pkg.subarray(0, pkg.length - 1), 'cores3'), null);
  assert.equal(mergedImage(boot.subarray(0, 0x8000), pkg, 'cores3'), null);
  assert.ok(Object.keys(IMAGES).length === 7 && Object.values(IMAGES).flat().every((id) => id.length <= 16));
});

test('merged image check: bootloader at the chip\'s offset, for that chip', () => {
  const esp32 = { CHIP_NAME: 'ESP32', BOOTLOADER_FLASH_OFFSET: 0x1000, IMAGE_CHIP_ID: 0 };
  const s3 = { CHIP_NAME: 'ESP32-S3', BOOTLOADER_FLASH_OFFSET: 0x0, IMAGE_CHIP_ID: 9 };
  assert.equal(checkMergedImage(fullImage('core2-v13', '1.0.0', 100), esp32), null);
  assert.equal(checkMergedImage(fullImage('epaper-1in54-v2', '1.0.0', 100), s3), null);
  assert.match(checkMergedImage(fullImage('core2-v13', '1.0.0', 100), s3), /bootloader/);
  const s3OnEsp32 = fullImage('epaper-1in54-v2', '1.0.0', 100);
  s3OnEsp32.set(appImage(9, 'x', 0).subarray(0, 24), 0x1000);
  assert.match(checkMergedImage(s3OnEsp32, esp32), /another chip/);
});

test('MAC masking and MD5', () => {
  assert.equal(maskMac('70:04:1d:d7:ea:38'), '••:••:••:••:EA:38');
  assert.equal(maskMacs('MAC: 70:04:1d:d7:ea:38, again 02:00:00:00:12:34.'), 'MAC: ••:••:••:••:EA:38, again ••:••:••:••:12:34.');
  for (const n of [0, 55, 56, 64, 1000, 70000]) {
    const d = new Uint8Array(n).map((_, i) => (i * 31 + 7) & 0xff);
    assert.equal(md5Hex(d), createHash('md5').update(d).digest('hex'), `md5 of ${n} bytes`);
  }
});

// ---- the flasher against the fake board

// (every flash layout: 16 MB, 8 MB, the S3 with 32 MB, the P4 with 16 and 32 MB)
const CHIP_NAMES = { esp32: 'ESP32', esp32s3: 'ESP32-S3', esp32p4: 'ESP32-P4' };
const LAYOUTS = ['core2-v13', 'epaper-1in54-v2', 'cores3', BOARDS.find((b) => b.soc === 'esp32s3' && b.flashMb === 32).id, 'corep4x', 'tab5-p4x', BOARDS.find((b) => b.soc === 'esp32p4' && b.flashMb === 32).id];
for (const [board, erase] of [...new Set(LAYOUTS)].flatMap((b) => [[b, false], [b, true]])) {
  test(`flasher: ${board}, ${erase ? 'erase everything' : 'keep settings'}`, async () => {
    const port = createFakePort({ board });
    const st = new Station(port, quiet);
    const info = await st.connect();
    const l = LAYOUT[board];
    assert.equal(info.chipName, CHIP_NAMES[l.chip]);
    assert.equal(info.flashBytes, l.flashBytes);
    assert.equal(mismatch(boardById(board), info), null);
    assert.deepEqual(info.installed, { app: { version: '0.1.0', project: 'station-fw', date: '2026-12-13' }, slot: 'ota_1', settingsAt: l.kv });
    assert.match(info.mac, /^••:••:••:••:[0-9A-F]{2}:[0-9A-F]{2}$/);
    const img = fullImage(board, '0.1.0', 50000);
    const phases = new Set();
    await st.install(img, { erase, onProgress: (p) => phases.add(p) });
    await st.restart();
    const d = port.device;
    assert.deepEqual(d.flash.subarray(0, img.length), img);
    assert.equal(d.flash[l.kv] === KV_MARK[0], !erase, 'kv');
    assert.deepEqual([...phases], erase ? ['erase', 'write'] : ['write']);
    assert.equal(d.boots.at(-1), 'app');
    assert.equal(d.forceDownload, false);
    assert.equal(port.isOpen, false);
  });
}

test('flasher: S3 whose firmware re-creates its USB device after an open that reset it', async () => {
  const serial = new FakeSerial();
  const port = createFakePort({ board: 'epaper-1in54-v2', macOpen: true, reenumerate: true, stallInApp: true }, serial);
  const lines = [];
  const st = new Station(port, (s) => lines.push(s), serial);
  const info = await st.connect();
  assert.equal(info.chipName, 'ESP32-S3');
  assert.ok(lines.some((s) => /found it again/.test(s)), 'the port was picked up again');
  await st.restart();
});

test('flasher: bytes in odd bursts, larger and smaller than 255', async () => {
  for (const board of ['epaper-1in54-v2', 'core2-v13']) {
    const port = createFakePort({ board, bursty: true });
    const st = new Station(port, quiet);
    const info = await st.connect();
    assert.equal(info.installed.app.version, '0.1.0');
    const img = fullImage(board, '0.1.0', 120000);
    await st.install(img, { erase: false, onProgress() {} });
    await st.restart();
    assert.deepEqual(port.device.flash.subarray(0, img.length), img, board);
  }
});

test('flasher: a stalled version read costs seconds, then the connection starts over without it', async () => {
  const port = createFakePort({ board: 'epaper-1in54-v2', loseReadBytes: 1 });
  const lines = [];
  const st = new Station(port, (s) => lines.push(s));
  const t = Date.now();
  const info = await st.connect();
  assert.ok(Date.now() - t < 8000, `took ${Date.now() - t} ms`);
  assert.equal(info.installed, null);
  assert.ok(lines.some((s) => /connecting again without it/.test(s)));
  const img = fullImage('epaper-1in54-v2', '0.1.0', 50000);
  await st.install(img, { erase: false, onProgress() {} });
  await st.restart();
  assert.deepEqual(port.device.flash.subarray(0, img.length), img);
});

test('flasher: no answer fails in seconds, busy port is told apart, no reset when asked', async () => {
  const t = Date.now();
  await assert.rejects(new Station(createFakePort({ board: 'epaper-1in54-v2', silent: true }), quiet).connect(), (e) => e instanceof FlashError && e.code === 'noAnswer');
  assert.ok(Date.now() - t < 15000);
  await assert.rejects(new Station(createFakePort({ board: 'core2-v13', busy: true }), quiet).connect(), (e) => e.code === 'busy');
  const port = createFakePort({ board: 'epaper-1in54-v2', inRom: true });
  const st = new Station(port, quiet);
  await st.connect({ reset: false });
  assert.deepEqual(port.device.boots, []);
  await st.restart();
  assert.deepEqual(port.device.boots, ['app']);
});

test('flasher: an ESP32-P4 before v3 is told apart', async () => {
  const st = new Station(createFakePort({ board: 'corep4x', revision: 103 }), quiet);
  const info = await st.connect();
  assert.equal(info.revision, 103);
  assert.equal(mismatch(boardById('corep4x'), info), 'revision');
  await st.restart();
});

// The page in headless Chrome: a fake board behind a mocked navigator.serial (fake-esp.mjs),
// the Worker in front of a mocked GitHub (server.mjs). Every state the window can be in, with
// checks of what the board ends up with.
//
//   node test/ui.mjs                     the checks, light theme, 1440×900
//   node test/ui.mjs --shots DIR         also screenshots: both themes, 1440×900 and 1280×800,
//                                        a narrow window, and phones (390×844, 412×915)
import fs from 'node:fs';
import { serve } from './server.mjs';
import { launch } from './cdp.mjs';
import { ALL, ALL_PLAN, CANDIDATE_PLAN, OLD_ALL_PLAN, releaseAssets, releasesIndex } from './fixtures.mjs';

const args = process.argv.slice(2);
const shotsAt = args.includes('--shots') ? args[args.indexOf('--shots') + 1] : null;

// ---- GitHub, as the Worker sees it
// (two boards in the stable releases, every board in the newest candidate; then in a stable one
// too; and as on the day of the shared images: every board in the stable release has its own image)
const candidateAssets = await releaseAssets(CANDIDATE_PLAN);
const allAssets = await releaseAssets(ALL_PLAN);
const oldAssets = await releaseAssets(OLD_ALL_PLAN);
const upstream = { assets: candidateAssets, listDown: false, corrupt: false };
globalThis.fetch = async (url) => {
  url = String(url);
  if (url === 'https://github.com/exa-pub/microstation/releases/download/rc/releases.json') {
    return upstream.listDown ? new Response('no', { status: 503 }) : new Response(JSON.stringify(releasesIndex(upstream.assets)));
  }
  const m = /^https:\/\/github\.com\/exa-pub\/microstation\/releases\/download\/([^/]+)\/([^/]+)$/.exec(url);
  const body = m && upstream.assets[`${m[1]}/${m[2]}`];
  if (!body) return new Response('not found', { status: 404 });
  const bytes = upstream.corrupt && /\.(bin|gbfw)$/.test(m[2]) ? body.map((b, i) => (i === body.length - 1 ? b ^ 1 : b)) : body;
  return new Response(bytes, { headers: { 'content-length': String(bytes.length) } });
};

// The port chooser answers a while after the click, as a person picking a port does, so a check
// that does not wait for the connection attempt fails every time, not once in a while. `chosen`
// counts the ports handed out: the attempt has begun.
const SERIAL_SHIM = `
  window.__fake = { config: null, port: null, serial: null, chosen: 0 };
  const ready = import('/test/fixtures.mjs').then((m) => { window.__fake.serial = new m.FakeSerial(); return m; });
  Object.defineProperty(navigator, 'serial', { configurable: true, value: {
    async requestPort(opts) {
      window.__fake.filters = opts && opts.filters;
      const m = await ready;
      await new Promise((r) => setTimeout(r, 20));
      if (!window.__fake.config) throw new DOMException('No port selected by the user.', 'NotFoundError');
      window.__fake.port = m.createFakePort(window.__fake.config, window.__fake.serial);
      window.__fake.chosen++;
      return window.__fake.port;
    },
    async getPorts() { await ready; return window.__fake.serial.getPorts(); },
    addEventListener(t, f) { ready.then(() => window.__fake.serial.addEventListener(t, f)); },
    removeEventListener(t, f) { ready.then(() => window.__fake.serial.removeEventListener(t, f)); },
  } });`;

// where the window's parts are: [x, y, width, height]
const BOXES = `(() => { const r = (q) => { const b = document.querySelector(q).getBoundingClientRect(); return [b.x, b.y, b.width, b.height].map(Math.round); };
  return { title: r('.titlebar'), side: r('.sidebar'), status: r('.statusbar'), table: r('.table-wrap'), options: r('#options'), rcLabel: r('label.check') }; })()`;
const diff = (a, b) => Object.keys(a).filter((k) => JSON.stringify(a[k]) !== JSON.stringify(b[k])).map((k) => `${k} ${a[k]} → ${b[k]}`).join('; ');

const server = await serve();
const browser = await launch();
let failures = 0;
let shotCount = 0;

function check(cond, what) {
  if (!cond) { failures++; console.log(`FAIL ${what}`); } else console.log(`ok   ${what}`);
}

/** Choosing among all boards: before and after connecting, with two and with all of them released. */
async function boards({ open, connect, shot, C, text, rowsText, banner, shown, flashIs, kvIs }) {
  const ready = (page) => page.waitFor(`document.querySelectorAll('#rows tr:not(.skeleton)').length > 0`);
  const rows = (page) => page.eval(`[...document.querySelectorAll('.picker-row')].map((r) => r.id.slice(5))`);
  const isOpen = (page) => page.eval(`document.getElementById('picker').open`);
  const search = async (page, q) => { await page.eval(`document.getElementById('picker-search').select()`); await page.type(q); };
  const installDisabled = (page) => page.eval(`document.getElementById('install').disabled`);
  const done = async (page) => {
    await page.waitFor(`!document.getElementById('done').hidden || !document.getElementById('banner').hidden`, 30000);
    return !(await page.eval(`document.getElementById('done').hidden`));
  };

  // two boards released, the others in a candidate
  upstream.assets = candidateAssets;
  let page = await open();
  await ready(page);
  C((await page.eval(`document.querySelectorAll('#board-list li').length`)) === 2 && (await page.eval(`document.querySelector('.board-more').innerText`)).includes(`${ALL.length - 2} more boards in the release candidates`), 'boards: the two tested on hardware, and how many more the candidates have');
  await page.click('.board-more');
  C((await rows(page)).length === 2 && await shown(page, '#picker-later'), 'picker: the released boards, and a way to those of the candidates');
  await shot(page, '20-picker-two-boards');
  await page.click('#picker-rc');
  C((await rows(page)).length === ALL.length && !(await shown(page, '#picker-later')) && await page.eval(`document.getElementById('rc').checked`), 'picker: with the candidates every board');
  await search(page, 'm5stack tab5');
  C((await rows(page)).join() === 'tab5-p4x', 'picker: search by maker and name');
  await page.key('Enter');
  C(!(await isOpen(page)) && (await text(page, 'chosen-name')) === 'M5Stack Tab5' && (await rowsText(page)) === '0.2.0-rc.2*', 'picker: Enter chooses the match; its releases are listed');
  C((await text(page, 'chosen-test')).includes('Tested only in the emulator so far'), 'chosen: says how it was tested');
  await shot(page, '21-chosen');
  await page.close();
  page = await open();
  await ready(page);
  await connect(page, { board: 'cores3', installed: null });
  C(await isOpen(page) && (await rows(page)).length === 0 && (await text(page, 'picker-note')).startsWith('No stable release yet for a board like the connected one'), 'S3 with 16 MB, no stable release for it: the picker says so');
  await shot(page, '19-connected-only-candidates');
  await page.click('#picker-rc');
  C((await rows(page)).includes('cores3'), 'S3 with 16 MB: its boards in the candidates');
  await page.close();

  // every board released
  upstream.assets = allAssets;
  page = await open();
  await ready(page);
  C((await page.eval(`document.querySelector('.board-more').innerText`)).startsWith(`${ALL.length - 2} more boards`), 'boards: all released: how many more');
  await shot(page, '22-empty-all-boards');
  await page.click('.board-more');
  C((await rows(page)).length === ALL.length && (await rows(page)).slice(0, 2).sort().join() === 'core2-v13,epaper-1in54-v2' && !(await shown(page, '#picker-later')), 'picker: every board, those tested on hardware first');
  await shot(page, '23-picker');
  await search(page, 'waveshare 1.8');
  await shot(page, '24-picker-search');
  await page.key('ArrowDown');
  C((await page.eval(`document.querySelector('.picker-row.active').id === document.querySelectorAll('.picker-row')[1].id && document.getElementById('picker-search').getAttribute('aria-activedescendant') === document.querySelector('.picker-row.active').id`)), 'picker: the arrow keys move along the matches');
  await search(page, 'nothing like it');
  C((await rows(page)).length === 0 && (await text(page, 'picker-note')).includes('No board matches'), 'picker: no match says so');
  await page.key('Escape');
  C(!(await isOpen(page)), 'picker: Escape closes it');

  // a chip that many boards have: the person chooses, among those that fit
  // (where the board's id goes, the maker's firmware left something)
  await connect(page, { board: 'cores3', installed: null, idSector: Array(4096).fill(0x5a) });
  C(await isOpen(page) && await installDisabled(page) && (await page.eval(`document.getElementById('board').dataset.id`)) === '', 'S3 with 16 MB: no guess, the picker opens');
  const like = await rows(page);
  C(like.includes('cores3') && !like.includes('epaper-1in54-v2') && !like.includes('core2-v13') && !like.includes('tab5-p4x') && (await text(page, 'picker-note')).includes('ESP32-S3 with 16 MB'), `S3 with 16 MB: only the boards that fit (${like.length})`);
  await shot(page, '25-connected-picker');
  await page.key('Escape');
  C(await installDisabled(page) && (await text(page, 'sb-msg')) === 'Choose your board.', 'S3 with 16 MB: no install without a board');
  await shot(page, '26-connected-no-board');
  await page.click('#board');
  await search(page, 'cores3');
  await page.click('#pick-cores3');
  C(!(await installDisabled(page)) && (await text(page, 'board-note')).includes('Make sure this is your board') && (await text(page, 'board-test')).includes('emulator'), 'chosen: Install is on; the board must be this one, tested in the emulator');
  await shot(page, '27-connected-chosen');
  await page.click('#install');
  C(await done(page) && await flashIs(page, 'v0.2.0', 'cores3', 's3-touch-rect') && await kvIs(page, 0x820000, 'wifi'), 'CoreS3: the shared image and its id installed over leftovers, kv untouched');
  C(await shown(page, '#done-tell'), 'CoreS3: asks how it runs');
  await shot(page, '28-done-emulator-tested');
  await page.close();

  // the wrong board chosen the last time: installing again for the right one corrects it
  page = await open();
  await ready(page);
  await connect(page, { board: 'cores3', idSector: [...new TextEncoder().encode('MSBOARD1sensecap-watcher')] });
  await search(page, 'esp32-s3-box-3');
  await page.click('#pick-esp32-s3-box-3');
  await page.click('#install');
  C(await done(page) && await flashIs(page, 'v0.2.0', 'esp32-s3-box-3', 's3-touch-rect') && await kvIs(page, 0x820000, 'wifi'), 'wrong board before: the right id replaces it, kv untouched');
  await page.close();

  // an 8 MB board on its old partition table: the shared image has another, so it starts fresh;
  // on the new one its settings stay
  page = await open();
  await ready(page);
  await connect(page, { board: 'sticks3', kvAt: 0x760000 });
  await page.click('#board');
  await page.click('#pick-sticks3');
  C(await page.eval(`document.querySelector('input[name="mode"][value="keep"]').disabled && document.querySelector('input[name="mode"][value="erase"]').checked`) && (await text(page, 'keep-text')).startsWith('Not possible'), '8 MB, the old table: only Erase everything, and why');
  await shot(page, '30-8mb-starts-fresh');
  await page.click('#install');
  C(await done(page) && await flashIs(page, 'v0.2.0', 'sticks3', 's3-compact', 8) && await page.eval(`window.__fake.port.device.flash[0x760000] === 0xff`), '8 MB, the old table: installed fresh');
  await connect(page, { board: 'sticks3' }, '#again');
  await page.click('#board');
  await page.click('#pick-sticks3');
  C(await page.eval(`!document.querySelector('input[name="mode"][value="keep"]').disabled`), '8 MB, the new table: Keep is there');
  await page.eval(`document.querySelector('input[name="mode"][value="keep"]').click()`);
  await page.click('#install');
  C(await done(page) && await flashIs(page, 'v0.2.0', 'sticks3', 's3-compact', 8) && await kvIs(page, 0x7a0000, 'wifi'), '8 MB, the new table: kv untouched');
  await page.close();

  // the stable release still has an image per board: installed as before, back and forth
  upstream.assets = oldAssets;
  page = await open();
  await ready(page);
  await connect(page, { board: 'sticks3', kvAt: 0x760000 });
  await page.click('#board');
  await page.click('#pick-sticks3');
  C((await rowsText(page)) === '0.1.1*' && await page.eval(`!document.querySelector('input[name="mode"][value="keep"]').disabled`) && (await text(page, 'plan')).includes('none over the air'), 'an image per board: 8 MB keeps its settings on its table; says that it gets no updates');
  await page.click('#install');
  C(await done(page) && await flashIs(page, 'v0.1.1', 'sticks3') && await kvIs(page, 0x760000, 'wifi'), 'an image per board: installed, kv untouched');
  await connect(page, { board: 'cores3', idSector: [...new TextEncoder().encode('MSBOARD1cores3')] }, '#again');
  await page.click('#board');
  await page.click('#pick-cores3');
  await page.click('#rc');
  await page.click('#rows tr[data-tag="v0.2.0-rc.2"]');
  C(!(await text(page, 'plan')).includes('none over the air') && (await text(page, 'plan')).includes('s3-touch-rect-0.2.0-rc.2.gbfw'), 'its candidate: the shared image, with updates');
  await page.click('#install');
  C(await done(page) && await flashIs(page, 'v0.2.0-rc.2', 'cores3', 's3-touch-rect') && await kvIs(page, 0x820000, 'wifi'), '16 MB, from an image of its own to the shared one: kv untouched');
  await page.close();
  upstream.assets = allAssets;

  // the ESP32-P4: its flash layout, and revision v3 only
  page = await open();
  await ready(page);
  await connect(page, { board: 'corep4x', revision: 103 });
  C((await banner(page)) === 'oldRevision' && (await text(page, 'banner-body')).includes('v1.3'), 'ESP32-P4 v1: refused');
  await shot(page, '29-error-p4-revision');
  await connect(page, { board: 'corep4x', installed: null });
  const p4 = await rows(page);
  C(p4.includes('corep4x') && p4.every((id) => id.startsWith('p4-') || id === 'corep4x' || id === 'tab5-p4x'), `ESP32-P4 with 16 MB: its boards (${p4.length})`);
  await page.click('#pick-corep4x');
  await page.click('#install');
  C(await done(page) && await flashIs(page, 'v0.2.0', 'corep4x', 'p4') && await kvIs(page, 0xc20000, 'wifi') && await page.eval(`!window.__fake.port.device.forceDownload`), 'ESP32-P4: installed, kv untouched, booted the firmware');
  await page.close();

  // what cannot be, or is not the board chosen before
  page = await open();
  await ready(page);
  await connect(page, { board: 'cores3', flashMb: 4 });
  C((await banner(page)) === 'noBoard' && (await text(page, 'banner-body')).includes('ESP32-S3 with 4 MB'), 'S3 with 4 MB: no such board');
  await page.click('.board-more');
  await search(page, 'cores3');
  await page.key('Enter');
  await connect(page, { board: 'core2-v13' });
  C((await banner(page)) === 'wrongBoard' && await installDisabled(page) && !(await isOpen(page)), 'error: another board connected than the one chosen blocks Install');
  await shot(page, '09-error-wrong-board');
  await page.click('#board');
  C((await rows(page)).every((id) => id.startsWith('core2-')), 'wrong board: the picker lists those that fit');
  await page.click('#pick-core2-v13');
  C((await banner(page)) === null && !(await installDisabled(page)), 'wrong board: choosing the connected one clears it');
  C(page.errors.length === 0, `boards: no script errors ${page.errors.join('; ')}`);
  await page.close();
  upstream.assets = candidateAssets;
}

async function run({ width, height, dark, tag, checks }) {
  const shot = async (page, name) => {
    if (!shotsAt) return;
    await page.screenshot(`${shotsAt}/${tag}-${name}.png`);
    shotCount++;
  };
  const C = checks ? check : () => {};
  const open = async ({ serial = true } = {}) => {
    const page = await browser.newPage({ width, height, dark });
    // (without: as in Firefox or Safari, which have no Web Serial)
    await page.addInitScript(serial ? SERIAL_SHIM : 'delete Navigator.prototype.serial; delete navigator.serial;');
    await page.goto(server.url + '/');
    return page;
  };
  const shown = (page, q) => page.eval(`(() => { const e = document.querySelector(${JSON.stringify(q)}); return !!e && e.getClientRects().length > 0; })()`);
  const text = (page, id) => page.eval(`document.getElementById(${JSON.stringify(id)}).textContent`);
  const rowsText = (page) => page.eval(`[...document.querySelectorAll('#rows tr')].map((r) => r.querySelector('.ver').textContent + (r.classList.contains('selected') ? '*' : '')).join(' ')`);
  const banner = (page) => page.eval(`document.getElementById('banner').hidden ? null : document.getElementById('banner').dataset.code`);
  // one connection attempt, to its end: the page turns busy only once a port is chosen, a task
  // or more after the click, so "not busy" alone is also true before the attempt begins
  const connect = async (page, cfg, button = '#connect') => {
    const chosen = await page.eval(`window.__fake.config = ${JSON.stringify(cfg)}; window.__fake.chosen`);
    await page.click(button);
    await page.waitFor(`window.__fake.chosen > ${chosen} && document.getElementById('conn').dataset.state !== 'busy' && !document.getElementById('connect').disabled`, 20000);
  };
  // the flash holds the release's image, and for a shared one the board's id, alone in its sector
  const flashIs = (page, tag2, board, image = null, mb = 16) => page.eval(`(async () => {
    const f = window.__fake.port.device.flash;
    const get = async (name) => new Uint8Array(await (await fetch('/fw/${tag2}/' + name)).arrayBuffer());
    const at = (from, bytes) => bytes.length > 1000 && bytes.every((b, i) => f[from + i] === b);
    const app = (p) => p.subarray(128 + p[12] + (p[13] << 8));
    if (${!image}) return at(0, await get('${board}-${tag2.slice(1)}-full.bin'));
    const id = new TextDecoder().decode(f.subarray(0x12000, 0x12018)).replace(/\\0+$/, '');
    return at(0, await get('${image}-${tag2.slice(1)}-boot-${mb}mb.bin')) && at(0x20000, app(await get('${image}-${tag2.slice(1)}.gbfw')))
      && id === 'MSBOARD1${board}' && f.subarray(0x1201c, 0x13000).every((b) => b === 0xff) && f.subarray(0xf000, 0x11000).every((b) => b === 0xff); })()`);
  const kvIs = (page, at, text) => page.eval(`String.fromCharCode(...window.__fake.port.device.flash.subarray(${at}, ${at} + 4)) === ${JSON.stringify(text)}`);

  // 1 empty: releases, no device
  let page = await open();
  await page.waitFor(`document.querySelectorAll('#rows tr:not(.skeleton)').length > 0`);
  C((await rowsText(page)) === '0.1.1* 0.1.0', 'empty: stable releases, newest selected');
  C(await page.eval(`(() => { const s = document.querySelector('.statusbar').getBoundingClientRect(); return s.bottom === innerHeight && document.documentElement.scrollHeight === innerHeight; })()`), 'layout: the status bar ends at the window\'s bottom, nothing scrolls the page');
  C(await page.eval(`document.getElementById('install').disabled`), 'empty: Install is disabled');
  C(/^[\d.–]+ MB$/.test(await page.eval(`document.querySelector('#rows td.num').textContent`)), 'empty: image sizes shown before a board is known');
  C(await shown(page, '#intro') && (await page.eval(`document.getElementById('intro').textContent`)).includes('A pocket client for your Grok bots'), 'empty: the intro says what MicroStation is');
  C(await page.eval(`document.querySelector('.sidebar').scrollHeight <= document.querySelector('.sidebar').clientHeight`), 'empty: the sidebar fits without scrolling');
  C(!(await shown(page, '#serial-notice')) && !(await page.eval(`document.getElementById('connect').disabled`)), 'empty: with Web Serial, Connect is enabled and no notice');
  await shot(page, '01-empty');
  const boxesEmpty = await page.eval(BOXES);

  // 2 Core2 connected: detected, installed version from ota_1
  await connect(page, { board: 'core2-v13' });
  C(await page.eval(`window.__fake.filters.some((f) => f.usbVendorId === 0x303a) && window.__fake.filters.some((f) => f.usbVendorId === 0x1a86)`), 'connect: the port chooser filters by the makers of USB ports');
  C((await page.eval(`document.getElementById('board').dataset.id`)) === 'core2-v13', 'connected: Core2 recognised by its chip');
  C((await text(page, 'p-installed')).includes('0.1.0') && (await text(page, 'p-slot')) === 'ota_1', 'connected: installed 0.1.0, booting ota_1');
  C((await page.eval(`[...document.querySelectorAll('#rows tr')].map((r) => r.querySelector('td:nth-child(2)').textContent).join(' | ')`)) === '0.1.1Latest | 0.1.0Installed', 'connected: Latest and Installed marked');
  C((await text(page, 'p-mac')) === '••:••:••:••:12:34', 'connected: MAC masked');
  C((await text(page, 'p-flash')) === '16 MB', 'connected: flash size');
  C(!(await page.eval(`document.getElementById('install').disabled`)), 'connected: Install is enabled');
  C(!(await shown(page, '#intro')) && await shown(page, '#device-info'), 'connected: the intro collapses, the device takes the sidebar');
  const boxesConnected = await page.eval(BOXES);
  C(JSON.stringify(boxesConnected) === JSON.stringify(boxesEmpty), `layout: connecting moves nothing ${diff(boxesEmpty, boxesConnected)}`);
  await shot(page, '02-connected');

  // 3 release candidates; neither they nor the console move anything around them
  const boxesBefore = await page.eval(BOXES);
  await page.click('#rc');
  C((await rowsText(page)) === '0.2.0-rc.2 0.2.0-rc.1 0.1.1* 0.1.0', 'rc on: candidates listed, the stable one stays selected');
  C((await page.eval(`[...document.querySelectorAll('#rows .chan')].map((c) => c.textContent).join()`)) === 'RC,RC,Stable,Stable', 'rc on: channels');
  const withRc = await page.eval(BOXES);
  C(JSON.stringify(withRc) === JSON.stringify(boxesBefore), `layout: the RC toggle moves nothing ${diff(boxesBefore, withRc)}`);
  await shot(page, '03-rc');
  await page.click('#rc');
  await page.click('#console-toggle');
  const withConsole = await page.eval(BOXES);
  const fixed = (b) => ({ title: b.title, status: b.status, side: b.side.slice(0, 3), table: b.table, options: b.options });
  C(JSON.stringify(fixed(withConsole)) === JSON.stringify(fixed(boxesBefore)), `layout: the console resizes the panes and moves nothing ${diff(fixed(boxesBefore), fixed(withConsole))}`);
  await shot(page, '03b-console');
  await page.click('#console-toggle');

  // 4 installing (held at a block mid-way), 5 done: keep WiFi and sign-in
  await page.eval(`window.__fake.port.device.pauseAtBlock = 5`);
  await page.click('#install');
  await page.waitFor(`window.__fake.port.device.paused`, 20000);
  await page.eval(`document.getElementById('console-toggle').click()`);
  C((await page.eval(`document.querySelector('#stages li.now').dataset.stage`)) === 'write', 'installing: the Write stage is current');
  await shot(page, '04-installing');
  await page.eval(`window.__fake.port.device.paused.resume()`);
  await page.waitFor(`!document.getElementById('done').hidden || !document.getElementById('banner').hidden`, 30000);
  C(!(await page.eval(`document.getElementById('done').hidden`)), 'done: confirmation shown');
  C(await flashIs(page, 'v0.1.1', 'core2-v13'), 'done: the image is on the flash at 0x0');
  C(await page.eval(`String.fromCharCode(...window.__fake.port.device.flash.subarray(0x820000, 0x820004)) === 'wifi'`), 'done (keep): kv untouched');
  C((await page.eval(`window.__fake.port.device.boots.join(',')`)).endsWith('rom,app'), 'done: the board booted into the firmware');
  C(await page.eval(`!window.__fake.port.isOpen`), 'done: the port is closed');
  C(!(await page.eval(`/([0-9a-f]{2}:){5}[0-9a-f]{2}/i.test(document.getElementById('log').textContent)`)), 'console: no full MAC address');
  await page.eval(`document.getElementById('console-toggle').click()`);
  await shot(page, '05-done');
  await page.close();

  // ESP32-S3, erase everything: the download loop must not happen, kv is gone
  page = await open();
  await page.waitFor(`document.querySelectorAll('#rows tr:not(.skeleton)').length > 0`);
  await connect(page, { board: 'epaper-1in54-v2' });
  C((await page.eval(`document.getElementById('board').dataset.id`)) === 'epaper-1in54-v2', 'S3: e-paper board recognised');
  C((await rowsText(page)) === '0.1.1* 0.1.0', 'S3: the releases with an e-paper image');
  await page.eval(`document.querySelector('input[name="mode"][value="erase"]').click()`);
  await shot(page, '06-s3-erase');
  await page.click('#install');
  await page.waitFor(`!document.getElementById('done').hidden || !document.getElementById('banner').hidden`, 30000);
  C(!(await page.eval(`document.getElementById('done').hidden`)), 'S3 done');
  C(await page.eval(`window.__fake.port.device.flash[0x760000] === 0xff`), 'S3 done (erase): kv erased');
  C(await page.eval(`window.__fake.port.device.boots.at(-1) === 'app' && !window.__fake.port.device.forceDownload`), 'S3 done: booted the firmware, forced download boot cleared');
  await page.close();

  // what is installed keeps its settings elsewhere: nothing can stay, and the page says so
  page = await open();
  await page.waitFor(`document.querySelectorAll('#rows tr:not(.skeleton)').length > 0`);
  await connect(page, { board: 'epaper-1in54-v2', kvAt: 0x7a0000 });
  C(await page.eval(`document.querySelector('input[name="mode"][value="keep"]').disabled && document.querySelector('input[name="mode"][value="erase"]').checked`), 'another layout: only Erase everything');
  C((await text(page, 'keep-text')).startsWith('Not possible'), 'another layout: says that the install starts fresh');
  await page.click('#install');
  await page.waitFor(`!document.getElementById('done').hidden || !document.getElementById('banner').hidden`, 30000);
  C(!(await page.eval(`document.getElementById('done').hidden`)), 'another layout: done');
  C(await page.eval(`window.__fake.port.device.flash[0x7a0000] === 0xff`), 'another layout: the old settings are erased');
  await page.close();

  // ESP32-S3 as a Mac may show it: opening resets it into the firmware, which stops reading and
  // re-creates its USB device; the reset into the loader must win, or the port be found again
  page = await open();
  await page.waitFor(`document.querySelectorAll('#rows tr:not(.skeleton)').length > 0`);
  await connect(page, { board: 'epaper-1in54-v2', macOpen: true, reenumerate: true, stallInApp: true });
  C((await page.eval(`document.getElementById('board').dataset.id`)) === 'epaper-1in54-v2', 'S3 behind a resetting open and a re-enumerating USB: connected');
  await page.click('#connect'); // disconnect
  // BOOT held while plugging in: the loader waits, Connect without reset
  await page.click('#connect-more');
  C(await page.eval(`!document.getElementById('connect-menu').hidden && document.activeElement.id === 'connect-noreset'`), 'connect menu opens with Connect without reset focused');
  await shot(page, '14-connect-menu');
  await connect(page, { board: 'epaper-1in54-v2', inRom: true }, '#connect-noreset');
  C((await page.eval(`document.getElementById('conn').dataset.state`)) === 'on' && (await page.eval(`window.__fake.port.device.boots.length`)) === 0 && (await text(page, 'log')).includes('Attempt 1/2: no reset'), 'connect without reset: no reset, connected');
  await page.close();

  await boards({ open, connect, shot, C, text, rowsText, banner, shown, flashIs, kvIs });

  // errors
  page = await open();
  await page.waitFor(`document.querySelectorAll('#rows tr:not(.skeleton)').length > 0`);
  await connect(page, { board: 'core2-v13', busy: true });
  C((await banner(page)) === 'busy', 'error: port busy');
  await shot(page, '07-error-busy');
  await connect(page, { board: 'epaper-1in54-v2', silent: true });
  C((await banner(page)) === 'noAnswer' && (await text(page, 'banner-body')).includes('BOOT'), 'error: S3 does not answer → hold BOOT');
  C((await text(page, 'banner-action')) === 'Try again' && (await text(page, 'banner-action2')) === 'Connect without reset', 'error: S3 banner offers Try again and Connect without reset');
  await shot(page, '08-error-boot');
  await connect(page, { board: 'core2-v13' });
  upstream.corrupt = true;
  await page.send('Network.clearBrowserCache');
  const before = await page.eval(`Array.from(window.__fake.port.device.flash.subarray(0, 64)).join()`);
  await page.click('#install');
  await page.waitFor(`!document.getElementById('banner').hidden`, 20000);
  upstream.corrupt = false;
  C((await banner(page)) === 'checksum', 'error: checksum mismatch');
  C((await page.eval(`Array.from(window.__fake.port.device.flash.subarray(0, 64)).join()`)) === before && (await page.eval(`window.__fake.port.device.blocks === 0`)), 'checksum mismatch: nothing written');
  await shot(page, '10-error-checksum');
  await page.click('#banner-action'); // Retry
  await page.waitFor(`!document.getElementById('done').hidden`, 30000);
  C(true, 'checksum: Retry installs');
  await page.close();

  upstream.listDown = true;
  page = await open();
  await page.waitFor(`!document.getElementById('banner').hidden`);
  C((await banner(page)) === 'releases', 'error: releases unavailable');
  await shot(page, '11-error-releases');
  upstream.listDown = false;
  await page.close();

  // Firefox, Safari: the whole window with real releases; Connect and Install disabled, and why
  page = await open({ serial: false });
  await page.waitFor(`document.querySelectorAll('#rows tr:not(.skeleton)').length > 0`);
  C(await shown(page, '.window') && !(await shown(page, '#mobile')), 'no Web Serial: the window, not the phone page');
  C((await rowsText(page)) === '0.1.1* 0.1.0', 'no Web Serial: the releases listed, newest selected');
  C(await page.eval(`['connect', 'connect-more', 'install'].every((id) => document.getElementById(id).disabled)`), 'no Web Serial: Connect, its menu and Install are disabled');
  C((await page.eval(`document.getElementById('connect-group').title`)).includes('Chrome or Edge'), 'no Web Serial: Connect explains itself in a tooltip');
  C(await shown(page, '#serial-notice') && (await text(page, 'serial-notice')).includes('Installing needs Chrome or Edge on a computer'), 'no Web Serial: the notice in the sidebar');
  C(await page.eval(`(() => { const n = document.getElementById('serial-notice'); const h = [...n.querySelectorAll('a')].map((a) => a.href);
    return h.includes('https://www.google.com/chrome/') && h.some((x) => x.endsWith('/docs/install/core2-v13.md')) && h.some((x) => x.endsWith('/docs/install/epaper-1in54-v2.md')); })()`), 'no Web Serial: links to Chrome and both install guides');
  C(await shown(page, '#intro') && !(await shown(page, '#boot-hint')), 'no Web Serial: the intro, no BOOT hint');
  C(await page.eval(`document.querySelector('.sidebar').scrollHeight <= document.querySelector('.sidebar').clientHeight`), 'no Web Serial: the sidebar fits without scrolling');
  C((await text(page, 'sb-msg')).includes('Chrome or Edge'), 'no Web Serial: the status bar says why');
  C(page.errors.length === 0, `no Web Serial: no script errors ${page.errors.join('; ')}`);
  await shot(page, '12-no-web-serial');
  await page.close();
}

// A phone, a tablet without Web Serial, or a narrow window: one column about MicroStation.
async function small({ width, height, dark, touch, serial, tag, checks }) {
  const C = checks ? (c, what) => check(c, `${tag}: ${what}`) : () => {};
  const page = await browser.newPage({ width, height, dark, touch, scale: touch && shotsAt ? 2 : 1 });
  await page.addInitScript(serial ? SERIAL_SHIM : 'delete Navigator.prototype.serial; delete navigator.serial;');
  await page.goto(server.url + '/');
  await page.waitFor(`!document.getElementById('m-latest').hidden`);
  const shown = (q) => page.eval(`(() => { const e = document.querySelector(${JSON.stringify(q)}); return !!e && e.getClientRects().length > 0; })()`);
  C(await shown('#mobile') && !(await shown('.window')), 'the phone page, not the window');
  C(await page.eval(`document.documentElement.scrollWidth <= innerWidth && [...document.querySelectorAll('#mobile *')].every((e) => e.getBoundingClientRect().right <= innerWidth + 0.5)`), 'nothing wider than the screen');
  const body = await page.eval(`document.getElementById('mobile').innerText`);
  C(['MicroStation', 'A pocket client for your Grok bots on M5Stack Core2, Waveshare e-paper and other ESP32 boards', 'Call a bot by voice', serial ? 'Installing needs a wider window' : 'Installing needs a computer', serial ? '960 pixels' : 'Chrome or Edge',
    'M5Stack Core2 v1.3', 'Waveshare ESP32-S3-ePaper-1.54 V2', '0.1.1'].every((t) => body.includes(t)), 'what it is, the boards, that it needs a computer, the latest release');
  C(await page.eval(`(() => { const h = [...document.querySelectorAll('#mobile a')].map((a) => a.href);
    return h.includes('https://github.com/exa-pub/microstation') && h.includes('https://github.com/exa-pub/microstation#readme')
      && h.some((x) => x.endsWith('/docs/install/core2-v13.md')) && h.some((x) => x.endsWith('/docs/install/epaper-1in54-v2.md')); })()`), 'links: GitHub, README, both install guides');
  C(await page.eval(`[...document.querySelectorAll('#mobile a')].every((a) => a.getBoundingClientRect().height >= 40)`), 'links are tap-sized');
  C((await shown('.m-widen')) === serial && (await shown('.m-no-serial')) === !serial, serial ? 'a narrow Chrome window: make it wider' : 'without Web Serial: a computer, not a wider window');
  C(page.errors.length === 0, `no script errors ${page.errors.join('; ')}`);
  if (shotsAt) {
    await page.screenshot(`${shotsAt}/${tag}.png`, { full: true });
    shotCount++;
  }
  // every board, to look up (the last phones: with all of them released)
  await page.click('.m-section .more-boards');
  await page.eval(`document.getElementById('picker-rc').offsetParent && document.getElementById('picker-rc').click()`);
  C((await page.eval(`document.querySelectorAll('.picker-row').length`)) === ALL.length, 'every board in the list');
  C(await page.eval(`(() => { const p = document.getElementById('picker'); return p.scrollWidth <= p.clientWidth && [...p.querySelectorAll('.picker-row *')].every((e) => e.getBoundingClientRect().right <= innerWidth); })()`), 'the list fits the screen');
  if (shotsAt) {
    await page.screenshot(`${shotsAt}/${tag}-picker.png`);
    await page.eval(`(() => { const s = document.getElementById('picker-search'); s.value = 'm5stack'; s.dispatchEvent(new Event('input')); })()`);
    await page.screenshot(`${shotsAt}/${tag}-picker-search.png`);
    shotCount += 2;
  }
  await page.click('.picker-row');
  C(await page.eval(`document.getElementById('picker').open`), 'a tap on a board chooses nothing');
  await page.click('#picker-close');
  C(!(await page.eval(`document.getElementById('picker').open`)), 'the list closes');
  await page.close();
}

const configs = shotsAt
  ? [[1440, 900], [1280, 800]].flatMap(([w, h]) => [false, true].map((dark) => ({ width: w, height: h, dark, tag: `${w}x${h}-${dark ? 'dark' : 'light'}` })))
  : [{ width: 1440, height: 900, dark: false, tag: 'light' }];
if (shotsAt) fs.mkdirSync(shotsAt, { recursive: true });
try {
  for (const [i, c] of configs.entries()) {
    console.log(`-- ${c.tag}`);
    await run({ ...c, checks: i === 0 });
  }
  console.log('-- phones, tablets, narrow windows');
  const phones = shotsAt
    ? [[390, 844], [412, 915]].flatMap(([w, h]) => [false, true].map((dark) => ({ width: w, height: h, dark, touch: true, serial: false, tag: `${w}x${h}-${dark ? 'dark' : 'light'}-phone` })))
    : [{ width: 390, height: 844, dark: false, touch: true, serial: false, tag: '390x844-light-phone' }];
  phones.push(
    { width: 1024, height: 1366, dark: false, touch: true, serial: false, tag: '1024x1366-light-tablet' },
    ...[false, true].map((dark) => ({ width: 900, height: 700, dark, touch: false, serial: true, tag: `900x700-${dark ? 'dark' : 'light'}-narrow` })),
  );
  for (const [i, c] of phones.entries()) await small({ ...c, checks: i === 0 || c.tag.includes('tablet') || i === phones.length - 2 });
} finally {
  await browser.close();
  await server.close();
}
console.log(`ui: ${failures ? failures + ' failed' : 'all passed'}${shotsAt ? `, ${shotCount} screenshots in ${shotsAt}` : ''}`);
process.exit(failures ? 1 : 0);

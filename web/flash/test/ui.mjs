// The page in headless Chrome: a fake board behind a mocked navigator.serial (fake-esp.mjs),
// the Worker in front of a mocked GitHub (server.mjs). Every state the window can be in, with
// checks of what the board ends up with.
//
//   node test/ui.mjs                     the checks, light theme, 1440×900
//   node test/ui.mjs --shots DIR         also screenshots: both themes, 1440×900 and 1280×800
import fs from 'node:fs';
import { serve } from './server.mjs';
import { launch } from './cdp.mjs';
import { githubReleases, releaseAssets } from './fixtures.mjs';

const args = process.argv.slice(2);
const shotsAt = args.includes('--shots') ? args[args.indexOf('--shots') + 1] : null;

// ---- GitHub, as the Worker sees it
const assets = await releaseAssets();
const upstream = { apiDown: false, corrupt: false, apiCalls: 0 };
globalThis.fetch = async (url) => {
  url = String(url);
  if (url.startsWith('https://api.github.com/repos/exa-pub/microstation/releases')) {
    upstream.apiCalls++;
    return upstream.apiDown ? new Response('rate limited', { status: 403 }) : new Response(JSON.stringify(githubReleases(assets)));
  }
  const m = /^https:\/\/github\.com\/exa-pub\/microstation\/releases\/download\/([^/]+)\/([^/]+)$/.exec(url);
  const body = m && assets[`${m[1]}/${m[2]}`];
  if (!body) return new Response('not found', { status: 404 });
  const bytes = upstream.corrupt && m[2].endsWith('.bin') ? body.map((b, i) => (i === body.length - 1 ? b ^ 1 : b)) : body;
  return new Response(bytes, { headers: { 'content-length': String(bytes.length) } });
};

const SERIAL_SHIM = `
  window.__fake = { config: null, port: null, serial: null };
  import('/test/fixtures.mjs').then((m) => { window.__fake.serial = new m.FakeSerial(); });
  Object.defineProperty(navigator, 'serial', { configurable: true, value: {
    async requestPort(opts) {
      window.__fake.filters = opts && opts.filters;
      if (!window.__fake.config) throw new DOMException('No port selected by the user.', 'NotFoundError');
      const m = await import('/test/fixtures.mjs');
      window.__fake.port = m.createFakePort(window.__fake.config, window.__fake.serial);
      return window.__fake.port;
    },
    async getPorts() { return window.__fake.serial ? window.__fake.serial.getPorts() : []; },
    addEventListener(t, f) { const go = () => window.__fake.serial ? window.__fake.serial.addEventListener(t, f) : setTimeout(go, 10); go(); },
    removeEventListener(t, f) { window.__fake.serial && window.__fake.serial.removeEventListener(t, f); },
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
  const text = (page, id) => page.eval(`document.getElementById(${JSON.stringify(id)}).textContent`);
  const rowsText = (page) => page.eval(`[...document.querySelectorAll('#rows tr')].map((r) => r.querySelector('.ver').textContent + (r.classList.contains('selected') ? '*' : '')).join(' ')`);
  const banner = (page) => page.eval(`document.getElementById('banner').hidden ? null : document.getElementById('banner').dataset.code`);
  const connect = async (page, cfg) => {
    await page.eval(`window.__fake.config = ${JSON.stringify(cfg)}`);
    await page.click('#connect');
    await page.waitFor(`document.getElementById('conn').dataset.state !== 'busy' && !document.getElementById('connect').disabled`, 20000);
  };
  const flashEq = (page, tag2, name, from = 0) => page.eval(`(async () => {
    const img = new Uint8Array(await (await fetch('/fw/${tag2}/${name}')).arrayBuffer());
    const f = window.__fake.port.device.flash;
    for (let i = 0; i < img.length; i++) if (f[${from} + i] !== img[i]) return false;
    return true; })()`);

  // 1 empty: releases, no device
  let page = await open();
  await page.waitFor(`document.querySelectorAll('#rows tr:not(.skeleton)').length > 0`);
  C((await rowsText(page)) === '0.1.1* 0.1.0', 'empty: stable releases, newest selected, no draft, no rolling rc');
  C(await page.eval(`(() => { const s = document.querySelector('.statusbar').getBoundingClientRect(); return s.bottom === innerHeight && document.documentElement.scrollHeight === innerHeight; })()`), 'layout: the status bar ends at the window\'s bottom, nothing scrolls the page');
  C(await page.eval(`document.getElementById('install').disabled`), 'empty: Install is disabled');
  C(/^[\d.–]+ MB$/.test(await page.eval(`document.querySelector('#rows td.num').textContent`)), 'empty: image sizes shown before a board is known');
  await shot(page, '01-empty');

  // 2 Core2 connected: detected, installed version from ota_1
  await connect(page, { board: 'core2-v13' });
  C(await page.eval(`window.__fake.filters.some((f) => f.usbVendorId === 0x303a) && window.__fake.filters.some((f) => f.usbVendorId === 0x1a86)`), 'connect: the port chooser filters by the boards\' USB ids');
  C((await page.eval(`document.getElementById('board').value`)) === 'core2-v13', 'connected: Core2 recognised by its chip');
  C((await text(page, 'p-installed')).includes('0.1.0') && (await text(page, 'p-slot')) === 'ota_1', 'connected: installed 0.1.0, booting ota_1');
  C((await page.eval(`[...document.querySelectorAll('#rows tr')].map((r) => r.querySelector('td:nth-child(2)').textContent).join(' | ')`)) === '0.1.1Latest | 0.1.0Installed', 'connected: Latest and Installed marked');
  C((await text(page, 'p-mac')) === '••:••:••:••:12:34', 'connected: MAC masked');
  C((await text(page, 'p-flash')) === '16 MB', 'connected: flash size');
  C(!(await page.eval(`document.getElementById('install').disabled`)), 'connected: Install is enabled');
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
  C(await flashEq(page, 'v0.1.1', 'core2-v13-0.1.1-full.bin'), 'done: the image is on the flash at 0x0');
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
  C((await page.eval(`document.getElementById('board').value`)) === 'epaper-1in54-v2', 'S3: e-paper board recognised');
  C((await rowsText(page)) === '0.1.1* 0.1.0', 'S3: the releases with an e-paper image');
  await page.eval(`document.querySelector('input[name="mode"][value="erase"]').click()`);
  await shot(page, '06-s3-erase');
  await page.click('#install');
  await page.waitFor(`!document.getElementById('done').hidden || !document.getElementById('banner').hidden`, 30000);
  C(!(await page.eval(`document.getElementById('done').hidden`)), 'S3 done');
  C(await page.eval(`window.__fake.port.device.flash[0x760000] === 0xff`), 'S3 done (erase): kv erased');
  C(await page.eval(`window.__fake.port.device.boots.at(-1) === 'app' && !window.__fake.port.device.forceDownload`), 'S3 done: booted the firmware, forced download boot cleared');
  await page.close();

  // ESP32-S3 as a Mac may show it: opening resets it into the firmware, which stops reading and
  // re-creates its USB device; the reset into the loader must win, or the port be found again
  page = await open();
  await page.waitFor(`document.querySelectorAll('#rows tr:not(.skeleton)').length > 0`);
  await connect(page, { board: 'epaper-1in54-v2', macOpen: true, reenumerate: true, stallInApp: true });
  C((await page.eval(`document.getElementById('board').value`)) === 'epaper-1in54-v2', 'S3 behind a resetting open and a re-enumerating USB: connected');
  await page.click('#connect'); // disconnect
  // BOOT held while plugging in: the loader waits, Connect without reset
  await page.eval(`window.__fake.config = { board: 'epaper-1in54-v2', inRom: true }`);
  await page.click('#connect-more');
  C(await page.eval(`!document.getElementById('connect-menu').hidden && document.activeElement.id === 'connect-noreset'`), 'connect menu opens with Connect without reset focused');
  await shot(page, '14-connect-menu');
  await page.click('#connect-noreset');
  await page.waitFor(`document.getElementById('conn').dataset.state === 'on'`, 20000);
  C((await page.eval(`window.__fake.port.device.boots.length`)) === 0 && (await text(page, 'log')).includes('Attempt 1/2: no reset'), 'connect without reset: no reset, connected');
  await page.close();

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
  await page.eval(`(() => { const s = document.getElementById('board'); s.value = 'epaper-1in54-v2'; s.dispatchEvent(new Event('change')); })()`);
  C((await banner(page)) === 'wrongChip' && (await page.eval(`document.getElementById('install').disabled`)), 'error: wrong board for the chip blocks Install');
  await shot(page, '09-error-wrong-board');
  await page.eval(`(() => { const s = document.getElementById('board'); s.value = 'core2-v13'; s.dispatchEvent(new Event('change')); })()`);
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

  upstream.apiDown = true;
  page = await open();
  await page.waitFor(`!document.getElementById('banner').hidden`);
  C((await banner(page)) === 'releases', 'error: releases unavailable');
  await shot(page, '11-error-releases');
  upstream.apiDown = false;
  await page.close();

  page = await open({ serial: false });
  await page.waitFor(`document.body.classList.contains('no-serial')`);
  C(await page.eval(`!document.getElementById('notice-unsupported').hidden`), 'no Web Serial: notice');
  await shot(page, '12-no-web-serial');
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
  if (shotsAt) {
    const page = await browser.newPage({ width: 900, height: 700 });
    await page.addInitScript(SERIAL_SHIM);
    await page.goto(server.url + '/');
    await page.screenshot(`${shotsAt}/900x700-light-13-narrow.png`);
    shotCount++;
  }
} finally {
  await browser.close();
  await server.close();
}
console.log(`ui: ${failures ? failures + ' failed' : 'all passed'}${shotsAt ? `, ${shotCount} screenshots in ${shotsAt}` : ''}`);
process.exit(failures ? 1 : 0);

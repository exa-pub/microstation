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
  C(await shown(page, '#intro') && (await page.eval(`document.getElementById('intro').textContent`)).includes('A pocket client for your Grok bots'), 'empty: the intro says what MicroStation is');
  C(await page.eval(`document.querySelector('.sidebar').scrollHeight <= document.querySelector('.sidebar').clientHeight`), 'empty: the sidebar fits without scrolling');
  C(!(await shown(page, '#serial-notice')) && !(await page.eval(`document.getElementById('connect').disabled`)), 'empty: with Web Serial, Connect is enabled and no notice');
  await shot(page, '01-empty');
  const boxesEmpty = await page.eval(BOXES);

  // 2 Core2 connected: detected, installed version from ota_1
  await connect(page, { board: 'core2-v13' });
  C(await page.eval(`window.__fake.filters.some((f) => f.usbVendorId === 0x303a) && window.__fake.filters.some((f) => f.usbVendorId === 0x1a86)`), 'connect: the port chooser filters by the boards\' USB ids');
  C((await page.eval(`document.getElementById('board').value`)) === 'core2-v13', 'connected: Core2 recognised by its chip');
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
  await page.click('#connect-more');
  C(await page.eval(`!document.getElementById('connect-menu').hidden && document.activeElement.id === 'connect-noreset'`), 'connect menu opens with Connect without reset focused');
  await shot(page, '14-connect-menu');
  await connect(page, { board: 'epaper-1in54-v2', inRom: true }, '#connect-noreset');
  C((await page.eval(`document.getElementById('conn').dataset.state`)) === 'on' && (await page.eval(`window.__fake.port.device.boots.length`)) === 0 && (await text(page, 'log')).includes('Attempt 1/2: no reset'), 'connect without reset: no reset, connected');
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
  C(['MicroStation', 'A pocket client for your Grok bots on M5Stack Core2 and Waveshare e-paper', 'Call a bot by voice', serial ? 'Installing needs a wider window' : 'Installing needs a computer', serial ? '960 pixels' : 'Chrome or Edge',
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

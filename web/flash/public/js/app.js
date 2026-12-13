// The flasher window: Device (sidebar), Firmware (releases and options), status bar, console.
import { BOARDS, boardById, boardFromChip, boardFromUsb, isUsbJtag, usbFilters } from './boards.js';
import { CHECKSUMS, defaultRelease, fullImageName, parseChecksums, parseReleases, releasesForBoard } from './releases.js';
import { checkMergedImage, sha256Hex } from './image.js';
import { FlashError, Station } from './flasher.js';

const $ = (id) => document.getElementById(id);
const MB = 1024 * 1024;
// Firefox, Safari and phones lack Web Serial: the window shows what it would do, without Connect
const SERIAL = 'serial' in navigator;
const NO_SERIAL = 'Installing needs Chrome or Edge on a computer: this browser lacks Web Serial.';

const state = {
  phase: 'idle', // idle | connecting | ready | installing | done
  port: null,
  station: null,
  device: null, // what Station.connect() read
  detected: null, // the board of the chip
  board: null, // the board chosen (the detected one unless overridden)
  releases: null, // parsed list, or an Error, or null while loading
  candidates: false,
  release: null,
  installed: null, // {release, board, erase} after an install
};

// ---- console

let logCount = 0;
const logLines = [];
function log(line, isError = false) {
  const text = String(line).replace(/\s+$/, '');
  if (!text) return;
  const now = new Date();
  const stamp = now.toTimeString().slice(0, 8) + '.' + String(now.getMilliseconds()).padStart(3, '0');
  const pre = $('log');
  const atEnd = pre.scrollHeight - pre.scrollTop - pre.clientHeight < 24;
  const row = document.createElement('div');
  row.className = isError ? 'l e' : 'l';
  const t = document.createElement('span');
  t.className = 't';
  t.textContent = stamp + '  ';
  row.append(t, text);
  pre.append(row);
  logLines.push(stamp + '  ' + text);
  logCount++;
  $('log-count').textContent = String(logCount);
  if (atEnd) pre.scrollTop = pre.scrollHeight;
}

function toggleConsole(open) {
  const show = open ?? $('console').hidden;
  $('console').hidden = !show;
  $('console-toggle').setAttribute('aria-expanded', String(show));
  if (show) $('log').scrollTop = $('log').scrollHeight;
}

// ---- errors

const ERRORS = {
  busy: () => ['The serial port is busy', 'Another program has it open: a serial monitor, espflash, the Arduino IDE or another browser tab. Close it and connect again.'],
  noAnswer: () => (isS3Port()
    ? ['The board did not answer', 'Its loader did not reply to any reset. Hold BOOT (the upper button) while you plug the USB cable in, release it, then choose Connect without reset. The console shows every step tried.']
    : ['The board did not answer', 'Unplug the USB cable, plug it in again and connect again. A charge-only cable carries no data: try another one. The console shows every step tried.']),
  unknownChip: (chip) => ['Not a supported board', `The chip is an ${chip}. MicroStation runs on the M5Stack Core2 v1.3 (ESP32) and the Waveshare ESP32-S3-ePaper-1.54 V2 (ESP32-S3).`],
  smallFlash: (size, board) => [`Only ${size} of flash`, `The ${board.name} has ${board.flashBytes / MB} MB. This looks like another board.`],
  wrongChip: (board) => ['The board does not match the chip', `The connected chip is an ${state.device.chipName}; the ${board.name} has an ${board.chip}. Choose the board that is connected.`],
  lost: () => ['The device was disconnected', 'Plug it in again and connect.'],
  releases: (detail) => ['Could not load the releases', `${detail}. Check the internet connection.`],
  download: (detail) => ['Download failed', `${detail}. Check the internet connection and try again. Nothing was written.`],
  checksum: () => ['Checksum mismatch', "The downloaded image does not match the release's checksums.txt. Nothing was written. Try again."],
  image: (detail) => ['The image does not fit this chip', `${detail} Nothing was written.`],
  write: (detail) => ['Writing failed', `${detail}. Connect again and install again; until an install completes the station may not start. The console shows where the transfer stopped.`],
};

function isS3Port() {
  const p = state.port || state.lastPort;
  return !!(p && p.getInfo && isUsbJtag(p.getInfo()));
}

function showError(code, ...args) {
  const [title, body] = ERRORS[code](...args);
  log(`${title}. ${body}`, true);
  $('banner-title').textContent = title;
  $('banner-body').textContent = body;
  $('banner').dataset.code = code;
  const action = { releases: 'Retry', download: 'Retry', checksum: 'Retry', noAnswer: 'Try again', write: 'Connect again' }[code];
  $('banner-action').hidden = !action;
  $('banner-action').textContent = action || '';
  // the e-paper board held in download mode needs no reset (and none may reach it)
  const second = (code === 'noAnswer' || code === 'write') && isS3Port() ? 'Connect without reset' : null;
  $('banner-action2').hidden = !second;
  $('banner-action2').textContent = second || '';
  $('banner').hidden = false;
  setStatus(title, 'err');
}
function clearError() {
  $('banner').hidden = true;
  delete $('banner').dataset.code;
}

// ---- rendering

function render() {
  renderConnection();
  renderDevice();
  renderReleases();
  renderOptions();
  renderAction();
}

function renderConnection() {
  const conn = $('conn');
  const btn = $('connect');
  const d = state.device;
  if (state.phase === 'connecting') {
    conn.dataset.state = 'busy';
    $('conn-text').textContent = 'Connecting…';
  } else if (state.station && d) {
    conn.dataset.state = 'on';
    $('conn-text').textContent = `${d.chipName} · ${usbName()}`;
  } else {
    conn.dataset.state = $('banner').hidden || !['busy', 'noAnswer', 'lost', 'unknownChip', 'smallFlash'].includes($('banner').dataset.code) ? 'none' : 'error';
    $('conn-text').textContent = 'No device';
  }
  btn.textContent = state.station ? 'Disconnect' : 'Connect…';
  btn.disabled = !SERIAL || state.phase === 'connecting' || state.phase === 'installing';
  $('connect-more').disabled = btn.disabled || !!state.station;
}

function usbName() {
  const info = state.port && state.port.getInfo ? state.port.getInfo() : {};
  const b = boardFromUsb(info);
  const u = b && b.usb.find((x) => x.vid === info.usbVendorId && x.pid === info.usbProductId);
  return u ? u.what.replace(/ USB-UART bridge$/, '').replace(/^ESP32-S3 /, '') : 'USB';
}

function renderDevice() {
  const d = state.device;
  for (const id of ['intro', 'device-empty', 'start', 'boards']) $(id).hidden = !!d;
  $('device-info').hidden = !d;
  if (!d) return;
  const sel = $('board');
  if (!sel.options.length) {
    for (const b of BOARDS) sel.add(new Option(b.name, b.id));
  }
  for (const o of sel.options) {
    const b = boardById(o.value);
    o.textContent = b === state.detected ? `${b.name} (detected)` : b.name;
  }
  sel.value = state.board ? state.board.id : '';
  sel.disabled = state.phase === 'installing';
  const note = $('board-note');
  const match = state.board && state.board.chip === d.chipName;
  note.className = 'field-note' + (match ? '' : ' bad');
  note.textContent = match
    ? (state.board === state.detected ? 'Recognised by its chip.' : 'Chosen by hand.')
    : `Needs an ${state.board.chip}; this is an ${d.chipName}.`;
  $('p-chip').textContent = d.chip || d.chipName;
  $('p-flash').textContent = d.flashSize ? d.flashSize.replace('MB', ' MB') : 'unknown';
  $('p-mac').textContent = d.mac || 'unknown';
  const info = state.port.getInfo ? state.port.getInfo() : {};
  $('p-usb').textContent = info.usbVendorId != null ? `${hex4(info.usbVendorId)}:${hex4(info.usbProductId)}` : 'unknown';
  const inst = d.installed;
  const installed = $('p-installed');
  installed.textContent = '';
  if (!inst) installed.textContent = 'Nothing found';
  else if (!inst.app) installed.textContent = 'No application';
  else if (inst.app.project === 'station-fw') {
    const v = document.createElement('span');
    v.className = 'mono';
    v.textContent = inst.app.version;
    installed.append('MicroStation ', v);
  } else {
    installed.textContent = 'Other firmware';
    const sub = document.createElement('span');
    sub.className = 'sub mono';
    sub.textContent = [inst.app.project, inst.app.version].filter(Boolean).join(' ');
    installed.append(sub);
  }
  $('p-slot').textContent = inst && inst.slot ? inst.slot : '—';
  $('guide').href = (state.board || state.detected).docs;
}

function boardReleases() {
  if (!Array.isArray(state.releases)) return [];
  if (state.board) return releasesForBoard(state.releases, state.board.id, { candidates: state.candidates });
  // no board yet: every release with an image for some board
  return state.releases.filter((r) => BOARDS.some((b) => releasesForBoard([r], b.id, { candidates: state.candidates }).length));
}

function pickDefaultRelease() {
  const list = boardReleases();
  if (!state.release || !list.includes(state.release)) state.release = defaultRelease(list);
}

function renderReleases() {
  const rows = $('rows');
  rows.textContent = '';
  $('rows-empty').hidden = true;
  const locked = state.phase === 'installing';
  $('rc').disabled = locked;
  if (state.releases === null || state.releases instanceof Error) {
    for (let i = 0; i < 3; i++) {
      const tr = rows.insertRow();
      tr.className = 'skeleton';
      for (let c = 0; c < 6; c++) tr.insertCell().textContent = '·';
    }
    $('fw-note').textContent = state.releases ? 'Not loaded' : 'Loading releases…';
    return;
  }
  const list = boardReleases();
  pickDefaultRelease();
  $('fw-note').textContent = state.board ? `Images for the ${state.board.name}` : 'Connect a device to see the images for its board';
  if (!list.length) {
    $('rows-empty').textContent = state.board
      ? (state.candidates ? `No release has an image for the ${state.board.name} yet.` : `No stable release for the ${state.board.name} yet. Show the release candidates to see test versions.`)
      : 'No releases yet.';
    $('rows-empty').hidden = false;
  }
  const newestStable = list.find((r) => !r.candidate);
  const inst = state.device && state.device.installed && state.device.installed.app;
  const installedVersion = inst && inst.project === 'station-fw' ? inst.version : null;
  for (const r of list) {
    const tr = rows.insertRow();
    tr.dataset.tag = r.tag;
    tr.classList.toggle('selected', r === state.release);
    tr.classList.toggle('disabled', locked);
    const sel = tr.insertCell();
    sel.innerHTML = '<label><input type="radio" name="release"><span class="radio"></span></label>';
    const input = sel.querySelector('input');
    input.value = r.tag;
    input.checked = r === state.release;
    input.disabled = locked;
    input.setAttribute('aria-label', `MicroStation ${r.version.text}`);
    input.addEventListener('change', () => selectRelease(r));
    const ver = tr.insertCell();
    const v = document.createElement('span');
    v.className = 'ver';
    v.textContent = r.version.text;
    ver.append(v);
    if (r === newestStable) ver.insertAdjacentHTML('beforeend', '<span class="chip-label latest">Latest</span>');
    if (installedVersion === r.version.text) ver.insertAdjacentHTML('beforeend', '<span class="chip-label installed">Installed</span>');
    const chan = tr.insertCell();
    chan.innerHTML = `<span class="chan${r.candidate ? ' rc' : ''}">${r.candidate ? 'RC' : 'Stable'}</span>`;
    const date = tr.insertCell();
    date.className = 'date';
    date.textContent = formatDate(r.date, true); // (candidates and releases often share a day)
    const size = tr.insertCell();
    size.className = 'num';
    // the board's image; before a board is known, the range over the boards' images
    const sizes = (state.board ? [state.board] : BOARDS)
      .map((b) => r.assets.get(fullImageName(b.id, r.version.text))).filter(Boolean);
    const lo = Math.min(...sizes) / MB, hi = Math.max(...sizes) / MB;
    size.textContent = !sizes.length ? '—' : lo.toFixed(2) === hi.toFixed(2) ? `${hi.toFixed(2)} MB` : `${lo.toFixed(2)}–${hi.toFixed(2)} MB`;
    const notes = tr.insertCell();
    notes.className = 'notes';
    notes.innerHTML = '<a rel="noopener" target="_blank">Release notes</a>';
    notes.firstChild.href = r.notes;
    tr.addEventListener('click', (e) => {
      if (e.target.closest('a') || locked) return;
      input.checked = true;
      selectRelease(r);
    });
  }
}

function selectRelease(r) {
  state.release = r;
  document.querySelectorAll('#rows tr').forEach((tr) => tr.classList.toggle('selected', tr.dataset.tag === r.tag));
  renderAction();
}

function renderOptions() {
  $('options').classList.toggle('locked', state.phase === 'installing');
  renderPlan();
  document.querySelectorAll('input[name="mode"]').forEach((i) => { i.disabled = state.phase === 'installing'; });
  const b = state.board;
  $('keep-text').textContent = 'Writes the firmware image only. Saved networks, the sign-in and apps stay.';
  $('erase-text').textContent = b
    ? `Erases all ${b.flashBytes / MB} MB before writing: WiFi, sign-in, apps and files are gone.`
    : 'Erases the whole flash before writing: WiFi, sign-in, apps and files are gone.';
}

/** What the install will do, in numbers: shown once a device and a version are chosen. */
function renderPlan() {
  const b = state.board;
  const r = state.release;
  const ok = state.station && b && r && b.chip === state.device.chipName;
  $('details').hidden = !ok;
  if (!ok) return;
  const name = fullImageName(b.id, r.version.text);
  const bytes = r.assets.get(name) || 0;
  const hex = (n) => '0x' + n.toString(16).toUpperCase().padStart(6, '0');
  const erase = installMode() === 'erase';
  const rows = [
    ['Image', `<span class="mono">${name}</span> <span class="muted">· ${(bytes / MB).toFixed(2)} MB, from the GitHub release ${r.tag}</span>`],
    ['Writes', erase
      ? `erases <span class="mono">${hex(0)} – ${hex(b.flashBytes)}</span>, then writes <span class="mono">${hex(0)} – ${hex(bytes)}</span>`
      : `<span class="mono">${hex(0)} – ${hex(bytes)}</span> <span class="muted">· bootloader, partition table, application</span>`],
    ['Keeps', erase ? '<span class="muted">nothing</span>' : `settings <span class="mono">${hex(b.settingsAt)}</span> <span class="muted">(WiFi, sign-in)</span> and the file system <span class="muted">(apps)</span>`],
    ['Checks', 'SHA-256 against <span class="mono">checksums.txt</span> before writing, MD5 of the flash after'],
    ['Then', 'a hard reset into the new firmware'],
  ];
  $('plan').innerHTML = rows.map(([k, v]) => `<dt>${k}</dt><dd>${v}</dd>`).join('');
}

function installMode() {
  return document.querySelector('input[name="mode"]:checked').value;
}

function readyProblem() {
  if (!SERIAL) return NO_SERIAL;
  if (!state.station) return 'Connect a station by USB to begin.';
  if (state.board.chip !== state.device.chipName) return 'Choose the board that matches the chip.';
  if (!state.release) return 'Choose a version.';
  return null;
}

function renderAction() {
  const btn = $('install');
  if (state.phase === 'installing') {
    btn.disabled = true;
    return;
  }
  $('stages').hidden = true;
  $('sb-meta').textContent = '';
  const problem = readyProblem();
  btn.disabled = !!problem || state.phase === 'connecting';
  btn.textContent = state.release && state.station ? `Install ${state.release.version.text}` : 'Install';
  if (state.phase === 'connecting') return setStatus('Connecting to the chip…');
  if (state.phase === 'done') return;
  if (!$('banner').hidden) return;
  if (problem) return setStatus(problem);
  setStatus(`Ready: MicroStation ${state.release.version.text} on the ${state.board.name}, ${installMode() === 'keep' ? 'keeping WiFi and sign-in' : 'erasing everything first'}.`);
}

function setStatus(text, kind = '') {
  const msg = $('sb-msg');
  msg.hidden = false;
  msg.textContent = text;
  msg.className = 'sb-msg' + (kind ? ' ' + kind : '');
}

const hex4 = (n) => (n == null ? '????' : n.toString(16).padStart(4, '0'));
const parseSize = (s) => {
  const m = /^(\d+)(KB|MB)$/.exec(s || '');
  return m ? +m[1] * (m[2] === 'MB' ? MB : 1024) : 0;
};
function formatDate(iso, withTime = false) {
  const d = iso ? new Date(iso) : null;
  if (!d || isNaN(d)) return '—';
  const day = d.toLocaleDateString('en-GB', { year: 'numeric', month: 'short', day: '2-digit' });
  return withTime ? `${day}, ${d.toLocaleTimeString('en-GB', { hour: '2-digit', minute: '2-digit' })}` : day;
}

// ---- connect

async function connect({ reset = true } = {}) {
  if (state.station) return disconnect();
  let port;
  try {
    port = await navigator.serial.requestPort({ filters: usbFilters() });
  } catch (e) {
    if (e && e.name !== 'NotFoundError') log('Port selection: ' + e, true);
    return; // the chooser was closed
  }
  clearError();
  showDone(false);
  state.port = port;
  state.lastPort = port;
  const info = port.getInfo ? port.getInfo() : {};
  const guess = boardFromUsb(info);
  log(`Port USB ${hex4(info.usbVendorId)}:${hex4(info.usbProductId)}${guess ? `, looks like the ${guess.name}` : ''}`);
  state.phase = 'connecting';
  render();
  try {
    const station = new Station(port, log, navigator.serial);
    if (!reset) log('Connecting without reset: the board should wait in download mode (BOOT held while plugging in).');
    const device = await station.connect({ reset });
    state.port = station.port; // a new object if the device re-enumerated
    const board = boardFromChip(device.chipName);
    log(`Chip ${device.chip || device.chipName}, flash ${device.flashSize || 'unknown'}, MAC ${device.mac || 'unknown'}`);
    if (!board) {
      await station.restart();
      state.phase = 'idle';
      return showError('unknownChip', device.chipName);
    }
    const bytes = parseSize(device.flashSize);
    if (bytes && bytes < board.flashBytes) {
      await station.restart();
      state.phase = 'idle';
      return showError('smallFlash', device.flashSize.replace('MB', ' MB'), board);
    }
    state.station = station;
    state.device = device;
    state.detected = board;
    state.board = board;
    state.phase = 'ready';
    pickDefaultRelease();
  } catch (e) {
    log(String((e && e.message) || e), true);
    state.port = null;
    state.phase = 'idle';
    showError(e instanceof FlashError ? e.code : 'noAnswer');
    if ($('banner').dataset.code === 'noAnswer') toggleConsole(true);
  } finally {
    render();
  }
}

async function disconnect() {
  const station = state.station;
  forget();
  render();
  if (station) {
    log('Disconnecting: the board restarts into its firmware.');
    await station.restart();
  }
}

function forget() {
  state.station = null;
  state.port = null;
  state.device = null;
  state.detected = null;
  state.board = null;
  state.phase = 'idle';
  pickDefaultRelease();
}

// ---- releases

async function loadReleases() {
  state.releases = null;
  renderReleases();
  try {
    const r = await fetch('/api/releases', { headers: { accept: 'application/json' } });
    if (!r.ok) throw new Error(`The server answered ${r.status}`);
    state.releases = parseReleases(await r.json());
    log(`Releases: ${state.releases.map((x) => x.tag).join(', ') || 'none'}`);
    if ($('banner').dataset.code === 'releases') clearError();
  } catch (e) {
    state.releases = e instanceof Error ? e : new Error(String(e));
    showError('releases', state.releases.message.replace(/\.$/, ''));
  }
  pickDefaultRelease();
  render();
  renderLatest();
}

/** The phone layout's latest release: the newest stable one with an image for some board. */
function renderLatest() {
  const list = Array.isArray(state.releases) ? state.releases.filter((r) => !r.candidate && BOARDS.some((b) => r.assets.has(fullImageName(b.id, r.version.text)))) : [];
  $('m-latest').hidden = !list.length;
  if (!list.length) return;
  $('m-latest-ver').textContent = list[0].version.text;
  $('m-latest-date').textContent = formatDate(list[0].date);
  $('m-latest-link').href = list[0].notes;
}

// ---- install

let meter = null;
async function install() {
  if (state.phase !== 'ready' || readyProblem()) return;
  const station = state.station;
  const r = state.release;
  const board = state.board;
  const erase = installMode() === 'erase';
  const name = fullImageName(board.id, r.version.text);
  clearError();
  state.phase = 'installing';
  render();
  $('sb-msg').hidden = true;
  $('stages').hidden = false;
  document.querySelector('[data-stage="erase"]').hidden = !erase;
  window.addEventListener('beforeunload', holdPage);
  log(`Install MicroStation ${r.version.text} on the ${board.name} (${erase ? 'erase everything first' : 'keep WiFi and sign-in'})`);
  let writing = false;
  try {
    stage('download', 0);
    let image, sums;
    try {
      [image, sums] = await Promise.all([
        fetchBytes(`/fw/${r.tag}/${name}`, r.assets.get(name), (got, total) => stage('download', got / total, got)),
        fetchBytes(`/fw/${r.tag}/${CHECKSUMS}`).then((b) => parseChecksums(new TextDecoder().decode(b))),
      ]);
    } catch (e) {
      throw new FlashError('download', String(e.message || e).replace(/\.$/, ''));
    }
    stage('check', null);
    const want = sums.get(name);
    const got = await sha256Hex(image);
    log(`${name}: ${image.length} bytes, SHA-256 ${got}${want === got ? ' (matches checksums.txt)' : ''}`);
    if (!want || want !== got) throw new FlashError('checksum', `expected ${want || 'no entry'}`);
    const bad = checkMergedImage(image, station.chip);
    if (bad) throw new FlashError('image', bad);

    writing = true;
    await station.install(image, {
      erase,
      onProgress: (p, f) => {
        if (p === 'write' && f >= 1) stage('verify', null);
        else stage(p, f, p === 'write' && f != null ? f : undefined);
      },
    });
    stage('restart', null);
    await station.restart();
    log('Done: the station restarts.');
    state.installed = { release: r, board, erase, device: state.device };
    forget();
    state.phase = 'done';
    showDone(true);
  } catch (e) {
    log(String((e && e.message) || e), true);
    if (writing) {
      await station.close();
      forget();
      showError('write', String((e && e.message) || e).replace(/\.$/, ''));
    } else {
      state.phase = 'ready';
      showError(e instanceof FlashError ? e.code : 'download', e.message);
    }
  } finally {
    window.removeEventListener('beforeunload', holdPage);
    meter = null;
    $('progress').classList.remove('indeterminate');
    $('bar').style.transform = 'scaleX(0)';
    render();
  }
}

function holdPage(e) {
  e.preventDefault();
  e.returnValue = '';
}

/** One stage of the install: fraction null = indeterminate; `amount` feeds the speed meter. */
function stage(name, fraction, amount) {
  const items = [...document.querySelectorAll('#stages li')];
  const at = items.findIndex((li) => li.dataset.stage === name);
  items.forEach((li, i) => {
    li.classList.toggle('now', i === at);
    li.classList.toggle('past', i < at);
  });
  $('progress').classList.toggle('indeterminate', fraction == null);
  $('bar').style.transform = fraction == null ? '' : `scaleX(${fraction})`;
  let meta = fraction == null ? '' : `${Math.floor(fraction * 100)}%`;
  if (amount !== undefined) {
    const now = performance.now();
    if (!meter || meter.stage !== name) meter = { stage: name, t0: now, a0: amount, rate: 0 };
    const dt = (now - meter.t0) / 1000;
    if (name === 'download' && dt > 0.2) meter.rate = (amount - meter.a0) / dt;
    if (name === 'write' && dt > 0.5) meter.rate = (amount - meter.a0) / dt; // fraction per second
    if (meter.rate > 0) {
      meta += name === 'download'
        ? ` · ${(meter.rate / 1024).toFixed(0)} KiB/s`
        : ` · ${Math.max(0, Math.round((1 - fraction) / meter.rate))} s left`;
    }
  }
  $('sb-meta').textContent = meta;
}

async function fetchBytes(url, expected, onProgress) {
  // not from the browser's cache: a damaged download must not come back on Retry
  const r = await fetch(url, { cache: 'no-store' });
  if (!r.ok) throw new Error(`The server answered ${r.status}`);
  const total = Number(r.headers.get('content-length')) || expected || 0;
  if (!r.body || !onProgress) return new Uint8Array(await r.arrayBuffer());
  const reader = r.body.getReader();
  const chunks = [];
  let got = 0;
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    chunks.push(value);
    got += value.length;
    if (total) onProgress(Math.min(got, total), total);
  }
  const out = new Uint8Array(got);
  let at = 0;
  for (const c of chunks) { out.set(c, at); at += c.length; }
  return out;
}

// ---- done

function showDone(on) {
  $('done').hidden = !on;
  $('firmware').hidden = on;
  if (!on) return;
  const { release: r, board, erase, device } = state.installed;
  $('done-title').textContent = `MicroStation ${r.version.text} is installed`;
  $('done-text').textContent = `The ${board.name} restarts into the new firmware. You can unplug it now.`;
  const props = $('done-props');
  props.textContent = '';
  const add = (k, v, mono) => {
    const dt = document.createElement('dt');
    dt.textContent = k;
    const dd = document.createElement('dd');
    dd.textContent = v;
    if (mono) dd.className = 'mono';
    props.append(dt, dd);
  };
  add('Board', board.name);
  add('Version', r.version.text + (r.candidate ? ' (release candidate)' : ''), true);
  add('Settings', erase ? 'Erased: set up WiFi and sign in again' : 'Kept: WiFi networks, sign-in and apps');
  add('MAC', device.mac || 'unknown', true);
  $('done-hint').textContent = board.chip === 'ESP32-S3'
    ? 'Screen unchanged after a minute? Unplug USB and plug it in again.'
    : 'Screen dark after a minute? Press the reset button on the bottom of the Core2.';
  setStatus(`Installed MicroStation ${r.version.text} on the ${board.name}.`, 'ok');
}

// ---- theme

function setTheme(dark) {
  document.documentElement.setAttribute('data-theme', dark ? 'dark' : 'light');
  $('theme').setAttribute('aria-label', dark ? 'Switch to light theme' : 'Switch to dark theme');
}

// ---- start

function start() {
  setTheme(document.documentElement.getAttribute('data-theme') === 'dark');
  $('theme').addEventListener('click', () => {
    const dark = document.documentElement.getAttribute('data-theme') !== 'dark';
    setTheme(dark);
    try { localStorage.setItem('theme', dark ? 'dark' : 'light'); } catch { /* private mode */ }
  });
  for (const list of document.querySelectorAll('.board-list')) {
    for (const b of BOARDS) {
      const li = document.createElement('li');
      li.innerHTML = `${b.icon}<b></b><span></span>`;
      li.querySelector('b').textContent = b.name;
      li.querySelector('span').textContent = `${b.chip} · ${b.flashBytes / MB} MB flash`;
      if (list.classList.contains('board-cards')) {
        li.insertAdjacentHTML('beforeend', '<a rel="noopener" target="_blank">Install guide</a>');
        li.querySelector('a').href = b.docs;
      }
      list.append(li);
    }
  }
  if (!SERIAL) {
    $('serial-notice').hidden = false;
    $('empty-text').hidden = true;
    $('boot-hint').hidden = true;
    for (const id of ['connect-group', 'connect', 'connect-more', 'install']) $(id).title = NO_SERIAL;
    $('connect').setAttribute('aria-describedby', 'serial-notice');
    $('copy-url').addEventListener('click', () => {
      navigator.clipboard.writeText(location.href.split('#')[0])
        .then(() => { $('copy-url').textContent = 'Link copied'; })
        .catch(() => { $('copy-url').textContent = location.host; });
    });
  }
  $('connect').addEventListener('click', () => connect());
  const menu = $('connect-menu');
  const openMenu = (open) => {
    menu.hidden = !open;
    $('connect-more').setAttribute('aria-expanded', String(open));
    if (open) $('connect-noreset').focus();
  };
  $('connect-more').addEventListener('click', (e) => { e.stopPropagation(); openMenu(menu.hidden); });
  $('connect-more').addEventListener('keydown', (e) => { if (e.key === 'ArrowDown') { e.preventDefault(); openMenu(true); } });
  menu.addEventListener('keydown', (e) => { if (e.key === 'Escape') { openMenu(false); $('connect-more').focus(); } });
  document.addEventListener('click', (e) => { if (!menu.hidden && !menu.contains(e.target)) openMenu(false); });
  $('connect-noreset').addEventListener('click', () => { openMenu(false); connect({ reset: false }); });
  $('board').addEventListener('change', (e) => {
    state.board = boardById(e.target.value);
    log(`Board set by hand: ${state.board.name}`);
    if (state.board.chip !== state.device.chipName) showError('wrongChip', state.board);
    else if ($('banner').dataset.code === 'wrongChip') clearError();
    pickDefaultRelease();
    render();
  });
  $('rc').addEventListener('change', (e) => {
    state.candidates = e.target.checked;
    pickDefaultRelease();
    render();
  });
  document.querySelectorAll('input[name="mode"]').forEach((i) => i.addEventListener('change', render));
  $('install').addEventListener('click', install);
  $('banner-close').addEventListener('click', () => { clearError(); render(); });
  $('banner-action').addEventListener('click', () => {
    const code = $('banner').dataset.code;
    clearError();
    if (code === 'releases') loadReleases();
    else if (code === 'noAnswer' || code === 'write') connect();
    else install();
  });
  $('banner-action2').addEventListener('click', () => {
    clearError();
    connect({ reset: false });
  });
  $('again').addEventListener('click', () => {
    showDone(false);
    state.phase = 'idle';
    render();
    connect();
  });
  $('console-toggle').addEventListener('click', () => toggleConsole());
  $('close-console').addEventListener('click', () => toggleConsole(false));
  $('copy-log').addEventListener('click', () => navigator.clipboard.writeText(logLines.join('\n')).catch(() => {}));
  $('clear-log').addEventListener('click', () => {
    $('log').textContent = '';
    logLines.length = 0;
    logCount = 0;
    $('log-count').textContent = '';
  });
  if (SERIAL) navigator.serial.addEventListener('disconnect', (e) => {
    // while connecting or installing, the Station deals with it (it finds a re-created port again)
    if (!state.port || e.target !== state.port || state.phase === 'installing' || state.phase === 'connecting') return;
    log('The device was unplugged.', true);
    forget();
    showError('lost');
    render();
  });
  render();
  loadReleases();
}

start();

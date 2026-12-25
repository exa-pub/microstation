// The flasher window: Device (sidebar), Firmware (releases and options), status bar, console.
import { BOARDS, boardById, boardsLike, isUsbJtag, mismatch, recognise, searchBoards, usbFilters, usbName } from './boards.js';
import { CHECKSUMS, boardsWithImages, defaultRelease, filesFor, parseChecksums, parseReleases, releasesForBoard, settingsOf, updatesItself } from './releases.js';
import { PARTITION_TABLE, checkMergedImage, mergedImage, parsePartitions, settingsAt, sha256Hex } from './image.js';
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
  board: null, // the board recognised or chosen; null: nobody knows yet
  picked: false, // the board was chosen by hand
  releases: null, // parsed list, or an Error, or null while loading
  candidates: false,
  release: null,
  mode: 'keep', // what the person chose: 'keep' or 'erase'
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
    ? ['The board did not answer', 'Its loader did not reply to any reset. Hold its BOOT button while you plug the USB cable in, release it, then choose Connect without reset. The console shows every step tried.']
    : ['The board did not answer', 'Unplug the USB cable, plug it in again and connect again. A charge-only cable carries no data: try another one. The console shows every step tried.']),
  noBoard: (device) => ['Not a supported board', `No supported board has ${BOARDS.some((b) => b.chip === device.chipName) ? chipText(device) : `an ${device.chipName}`}.`],
  noFlashSize: () => ['The flash did not answer', 'Its size could not be read, so the board cannot be checked. Unplug the USB cable, plug it in again and connect again.'],
  oldRevision: (device) => ['This chip is too old', `The ESP32-P4 boards need chip revision v3 or later; this one is v${Math.floor(device.revision / 100)}.${device.revision % 100}.`],
  wrongBoard: (board) => ['The board does not match', `The connected one has ${chipText(state.device)}; the ${board.name} has ${chipText({ ...board, chipName: board.chip })}. Choose the board that is connected.`],
  lost: () => ['The device was disconnected', 'Plug it in again and connect.'],
  releases: (detail) => ['Could not load the releases', `${detail}. Check the internet connection.`],
  download: (detail) => ['Download failed', `${detail}. Check the internet connection and try again. Nothing was written.`],
  checksum: () => ['Checksum mismatch', "The downloaded image does not match the release's checksums.txt. Nothing was written. Try again."],
  image: (detail) => ['The image does not fit this chip', `${detail} Nothing was written.`],
  layout: () => ['This version starts fresh', 'It keeps its settings in another place of the flash than what is installed, so WiFi, sign-in, apps and files cannot stay. Choose Erase everything first and install again. Nothing was written.'],
  write: (detail) => ['Writing failed', `${detail}. Connect again and install again; until an install completes the station may not start. The console shows where the transfer stopped.`],
};

/** "an ESP32-S3 with 16 MB of flash" */
function chipText({ chipName, flashBytes }) {
  return `an ${chipName} with ${flashBytes / MB} MB of flash`;
}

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
    $('conn-text').textContent = `${d.chipName} · ${usbName(state.port.getInfo ? state.port.getInfo() : {})}`;
  } else {
    conn.dataset.state = $('banner').hidden || !['busy', 'noAnswer', 'lost', 'noBoard', 'noFlashSize', 'oldRevision'].includes($('banner').dataset.code) ? 'none' : 'error';
    $('conn-text').textContent = 'No device';
  }
  btn.textContent = state.station ? 'Disconnect' : 'Connect…';
  btn.disabled = !SERIAL || state.phase === 'connecting' || state.phase === 'installing';
  $('connect-more').disabled = btn.disabled || !!state.station;
}

function renderDevice() {
  const d = state.device;
  for (const id of ['intro', 'device-empty', 'start', 'boards']) $(id).hidden = !!d;
  $('device-info').hidden = !d;
  renderMoreBoards();
  if (!d) return;
  const b = state.board;
  $('board').disabled = state.phase === 'installing';
  $('board').dataset.id = b ? b.id : '';
  $('board').classList.toggle('empty', !b);
  $('board-name').textContent = b ? b.name : 'Choose your board…';
  const wrong = b && mismatch(b, d);
  const others = boardsLike(d).filter((x) => x !== b).length;
  const note = $('board-note');
  note.className = 'field-note' + (wrong ? ' bad' : '');
  if (!b) note.textContent = `${others} boards have this chip and flash size: only you can tell which one it is.`;
  else if (wrong) note.textContent = `Needs ${chipText({ ...b, chipName: b.chip })}.`;
  else if (!others) note.textContent = 'Recognised by its chip and flash size.';
  else if (state.picked) note.textContent = `Make sure this is your board: ${others} others have the same chip and flash size, and a wrong choice does not work. To correct one, install again.`;
  else note.textContent = `Recognised by its chip and flash size. ${others} other boards have the same: choose yours if it is one of them.`;
  $('board-test').textContent = b ? testedText(b) : '';
  $('p-chip').textContent = d.chip || d.chipName;
  $('p-flash').textContent = `${d.flashBytes / MB} MB`;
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
  $('board-links').hidden = !b;
  if (!b) return;
  $('board-url').href = b.url;
  $('guide').href = b.docs;
}

/** How a board was tested, and what its owner should know, in a line. */
function testedText(b) {
  return (b.hardware ? 'Tested on hardware.' : 'Tested only in the emulator so far.') + (b.limit ? ` Known limit: ${b.limit}.` : '');
}

function boardReleases() {
  if (!Array.isArray(state.releases)) return [];
  if (state.board) return releasesForBoard(state.releases, state.board, { candidates: state.candidates });
  // no board yet: every release with an image for some board
  return state.releases.filter((r) => boardsWithImages([r], { candidates: state.candidates }).length);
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
  $('fw-note').textContent = state.board ? `Images for the ${state.board.name}` : state.device ? 'Choose your board to see its images' : 'Connect a device to see the images for its board';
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
      .map((b) => filesFor(r, b)?.bytes).filter(Boolean);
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
  renderOptions(); // (the plan, and whether the settings can stay, depend on the version)
  renderAction();
}

function renderOptions() {
  $('options').classList.toggle('locked', state.phase === 'installing');
  renderPlan();
  const fresh = startsFresh();
  document.querySelectorAll('input[name="mode"]').forEach((i) => {
    i.disabled = state.phase === 'installing' || (fresh && i.value === 'keep');
    i.checked = i.value === installMode();
  });
  const b = state.board;
  $('keep-text').textContent = fresh
    ? 'Not possible: this board\'s flash is laid out anew. Set up WiFi and sign in again after the install.'
    : 'Writes the firmware image only. Saved networks, the sign-in and apps stay.';
  $('erase-text').textContent = b
    ? `Erases all ${b.flashBytes / MB} MB before writing: WiFi, sign-in, apps and files are gone.`
    : 'Erases the whole flash before writing: WiFi, sign-in, apps and files are gone.';
}

/** What the install will do, in numbers: shown once a device and a version are chosen. */
function renderPlan() {
  const b = state.board;
  const r = state.release;
  const ok = state.station && b && r && !mismatch(b, state.device);
  $('details').hidden = !ok;
  if (!ok) return;
  const files = filesFor(r, b);
  if (!files) return;
  const name = files.full || files.package;
  const bytes = files.bytes;
  const hex = (n) => '0x' + n.toString(16).toUpperCase().padStart(6, '0');
  const erase = installMode() === 'erase';
  const rows = [
    ['Board', `${escapeHtml(b.name)} <span class="muted">· must be the one connected</span>`],
    ['Image', `<span class="mono">${name}</span> <span class="muted">· ${files.full ? '' : 'shared by the boards of this chip and kind of screen, '}${(bytes / MB).toFixed(2)} MB, from the GitHub release ${r.tag}</span>`],
    ['Writes', erase
      ? `erases <span class="mono">${hex(0)} – ${hex(b.flashBytes)}</span>, then writes <span class="mono">${hex(0)} – ${hex(bytes)}</span>`
      : `<span class="mono">${hex(0)} – ${hex(bytes)}</span> <span class="muted">· bootloader, partition table, ${files.full ? '' : 'board id, '}application</span>`],
    ['Keeps', erase ? '<span class="muted">nothing</span>' : `settings <span class="mono">${hex(settingsOf(r, b))}</span> <span class="muted">(WiFi, sign-in)</span> and the file system <span class="muted">(apps)</span>`],
    ['Checks', 'SHA-256 against <span class="mono">checksums.txt</span> before writing, MD5 of the flash after'],
    ['Then', 'a hard reset into the new firmware'],
    ...(updatesItself(r, b) ? [] : [['Updates', 'none over the air from this version: install the next one from this page']]),
  ];
  $('plan').innerHTML = rows.map(([k, v]) => `<dt>${k}</dt><dd>${v}</dd>`).join('');
}

/** What is installed has its settings elsewhere than the release's image: nothing of it can stay. */
function startsFresh() {
  const inst = state.device && state.device.installed;
  return !!(state.board && inst && inst.settingsAt !== null && inst.settingsAt !== settingsOf(state.release, state.board));
}

function installMode() {
  return startsFresh() ? 'erase' : state.mode;
}

function readyProblem() {
  if (!SERIAL) return NO_SERIAL;
  if (!state.station) return 'Connect a station by USB to begin.';
  if (!state.board) return 'Choose your board.';
  if (mismatch(state.board, state.device)) return 'Choose the board that matches the chip.';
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
const escapeHtml = (s) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;');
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
  log(`Port USB ${hex4(info.usbVendorId)}:${hex4(info.usbProductId)} (${usbName(info)})`);
  state.phase = 'connecting';
  render();
  try {
    const station = new Station(port, log, navigator.serial);
    if (!reset) log('Connecting without reset: the board should wait in download mode (BOOT held while plugging in).');
    const device = await station.connect({ reset });
    state.port = station.port; // a new object if the device re-enumerated
    log(`Chip ${device.chip || device.chipName}, flash ${device.flashBytes ? device.flashBytes / MB + ' MB' : 'unknown'}, MAC ${device.mac || 'unknown'}`);
    const refused = refusal(device);
    if (refused) {
      await station.restart();
      state.port = null;
      state.phase = 'idle';
      return showError(refused, device);
    }
    state.station = station;
    state.device = device;
    if (!state.picked) state.board = recognise(device);
    state.phase = 'ready';
    pickDefaultRelease();
    if (state.board && mismatch(state.board, device)) showError('wrongBoard', state.board);
  } catch (e) {
    log(String((e && e.message) || e), true);
    state.port = null;
    state.phase = 'idle';
    showError(e instanceof FlashError ? e.code : 'noAnswer');
    if ($('banner').dataset.code === 'noAnswer') toggleConsole(true);
  } finally {
    render();
  }
  // the chip does not say which board it is: ask
  if (state.device && !state.board) openPicker();
}

/** Why no board can be behind this chip (a key of ERRORS), or null. */
function refusal(device) {
  const chip = BOARDS.filter((b) => b.chip === device.chipName);
  if (chip.length && !device.flashBytes) return 'noFlashSize';
  if (chip.length && chip.every((b) => mismatch(b, device) === 'revision')) return 'oldRevision';
  return boardsLike(device).length ? null : 'noBoard';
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
  state.board = null;
  state.picked = false;
  state.phase = 'idle';
  pickDefaultRelease();
}

// ---- the picker: every board with an image, or those like the connected chip

/** The boards on offer in the releases shown, and those that only candidates have. */
function boardsOnOffer() {
  const releases = Array.isArray(state.releases) ? state.releases : [];
  const like = state.device ? boardsLike(state.device) : BOARDS;
  const all = boardsWithImages(releases, { candidates: true }).filter((b) => like.includes(b));
  const now = state.candidates ? all : boardsWithImages(releases).filter((b) => like.includes(b));
  return { now, later: all.length - now.length };
}

function showCandidates(on) {
  state.candidates = on;
  $('rc').checked = on;
  pickDefaultRelease();
  render();
}

function renderMoreBoards() {
  const { now, later } = boardsOnOffer();
  const more = now.filter((b) => !b.hardware).length;
  for (const el of document.querySelectorAll('.more-boards')) {
    el.hidden = !more && !later;
    el.querySelector('.more-title').textContent = more ? `${more} more boards` : `${later} more boards in the release candidates`;
  }
  // chosen before connecting
  const b = state.board;
  $('chosen').hidden = !b;
  $('chosen-name').textContent = b ? b.name : '';
  $('chosen-test').textContent = b ? testedText(b) : '';
}

const canChoose = () => $('mobile').getClientRects().length === 0;

function openPicker() {
  $('picker-search').value = '';
  $('picker-title').textContent = canChoose() ? 'Choose your board' : 'Boards';
  renderPicker();
  if (!$('picker').open) $('picker').showModal();
  // (a phone's keyboard would cover the list)
  if (canChoose()) $('picker-search').focus(); else $('picker-list').focus();
  const at = $('picker-list').querySelector('[aria-selected="true"]');
  if (at) at.scrollIntoView({ block: 'center' }); else $('picker-list').scrollTop = 0;
}

function renderPicker() {
  const { now, later } = boardsOnOffer();
  const query = $('picker-search').value;
  const found = searchBoards(now, query);
  const choose = canChoose();
  const like = state.device ? ` like the connected one: ${chipText(state.device)}` : '';
  $('picker-note').textContent = !now.length ? `No stable release yet for a board${like}.`
    : !found.length ? `No board matches “${query.trim()}”.`
      : `${found.length} ${found.length === 1 ? 'board' : 'boards'}${like}.`;
  $('picker-later').hidden = !later;
  $('picker-rc-text').textContent = `${later} ${now.length ? 'more' : 'boards'} in the release candidates`;
  const list = $('picker-list');
  list.textContent = '';
  let group = null;
  let title = null;
  for (const b of found) {
    const heading = b.hardware ? 'Tested on hardware' : b.kind;
    if (heading !== title) {
      title = heading;
      group = document.createElement('div');
      group.setAttribute('role', 'group');
      group.setAttribute('aria-label', heading);
      group.innerHTML = '<div class="picker-group" aria-hidden="true"><b></b><span></span></div>';
      group.querySelector('b').textContent = heading;
      if (!b.hardware) group.querySelector('span').textContent = 'tested in the emulator';
      list.append(group);
    }
    const row = document.createElement('div');
    row.className = 'picker-row';
    row.id = `pick-${b.id}`;
    row.setAttribute('role', 'option');
    row.setAttribute('aria-selected', String(b === state.board));
    row.innerHTML = '<b></b><span class="picker-screen"></span><span class="picker-sub"></span><code></code>';
    row.querySelector('b').textContent = b.name;
    row.querySelector('.picker-screen').textContent = b.screen;
    row.querySelector('.picker-sub').textContent = [`${b.chip}, ${b.flashMb} MB`, b.input, b.limit].filter(Boolean).join(' · ');
    row.querySelector('code').textContent = b.id;
    if (choose) row.addEventListener('click', () => chooseBoard(b));
    group.append(row);
  }
  list.classList.toggle('choose', choose);
  // Enter takes the first match of a search
  activate(query.trim() ? list.querySelector('.picker-row') : null);
}

/** Marks the row that Enter takes (the focus stays in the search field). */
function activate(row) {
  for (const r of $('picker-list').querySelectorAll('.active')) r.classList.remove('active');
  if (row && canChoose()) {
    row.classList.add('active');
    row.scrollIntoView({ block: 'nearest' });
    $('picker-search').setAttribute('aria-activedescendant', row.id);
  } else $('picker-search').removeAttribute('aria-activedescendant');
}

function pickerKey(e) {
  const rows = [...$('picker-list').querySelectorAll('.picker-row')];
  const at = rows.findIndex((r) => r.classList.contains('active'));
  if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    e.preventDefault();
    const to = e.key === 'ArrowDown' ? at + 1 : Math.max(at, 1) - 1;
    activate(rows[Math.min(to, rows.length - 1)] || null);
  } else if (e.key === 'Enter' && at >= 0 && canChoose()) {
    e.preventDefault();
    chooseBoard(boardById(rows[at].id.slice('pick-'.length)));
  }
}

function chooseBoard(b) {
  state.board = b;
  state.picked = true;
  $('picker').close();
  log(`Board chosen: ${b.name}`);
  if ($('banner').dataset.code === 'wrongBoard') clearError();
  pickDefaultRelease();
  render();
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
  const list = Array.isArray(state.releases) ? state.releases.filter((r) => boardsWithImages([r]).length) : [];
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
  const files = filesFor(r, board);
  const names = files.full ? [files.full] : [files.package, files.boot];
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
    let sums, parts;
    try {
      const get = (name, onProgress) => fetchBytes(`/fw/${r.tag}/${name}`, r.assets.get(name), onProgress);
      [sums, ...parts] = await Promise.all([
        get(CHECKSUMS).then((b) => parseChecksums(new TextDecoder().decode(b))),
        // (the first is the application: megabytes)
        ...names.map((name, i) => get(name, i ? undefined : (got, total) => stage('download', got / total, got))),
      ]);
    } catch (e) {
      throw new FlashError('download', String(e.message || e).replace(/\.$/, ''));
    }
    stage('check', null);
    for (const [i, name] of names.entries()) {
      const want = sums.get(name);
      const got = await sha256Hex(parts[i]);
      log(`${name}: ${parts[i].length} bytes, SHA-256 ${got}${want === got ? ' (matches checksums.txt)' : ''}`);
      if (!want || want !== got) throw new FlashError('checksum', `expected ${want || 'no entry'}`);
    }
    const image = files.full ? parts[0] : mergedImage(parts[1], parts[0], board.id);
    if (!image) throw new FlashError('image', 'The release\'s files are not as this page knows them.');
    const bad = checkMergedImage(image, station.chip);
    if (bad) throw new FlashError('image', bad);
    // (the image's own table: an older release can have another than the board's newest)
    const inst = state.device.installed;
    const at = settingsAt(parsePartitions(image.subarray(PARTITION_TABLE, PARTITION_TABLE + 0xc00)));
    if (!erase && inst && inst.settingsAt !== null && inst.settingsAt !== at) throw new FlashError('layout', '');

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
  $('done-hint').textContent = board.chip === 'ESP32'
    ? 'Screen dark after a minute? Press the reset button on the bottom of the Core2.'
    : 'Screen unchanged after a minute? Unplug USB and plug it in again.';
  $('done-tell').hidden = board.hardware;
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
    for (const b of BOARDS.filter((x) => x.hardware)) {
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
  $('board').addEventListener('click', openPicker);
  for (const more of document.querySelectorAll('.more-boards')) more.addEventListener('click', openPicker);
  $('picker-close').addEventListener('click', () => $('picker').close());
  $('picker').addEventListener('click', (e) => { if (e.target === $('picker')) $('picker').close(); }); // beside it
  $('picker-search').addEventListener('input', renderPicker);
  $('picker-search').addEventListener('keydown', pickerKey);
  $('picker-rc').addEventListener('click', () => {
    showCandidates(true);
    renderPicker();
    if (canChoose()) $('picker-search').focus();
  });
  $('rc').addEventListener('change', (e) => showCandidates(e.target.checked));
  document.querySelectorAll('input[name="mode"]').forEach((i) => i.addEventListener('change', () => { state.mode = i.value; render(); }));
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

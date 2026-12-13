// Headless smoke test of the *built* single-file page (dist/index.html).
//
// The inline scripts are executed in a node `vm` context with a minimal fake
// DOM; the test then types a password, presses the play button and captures
// the WAV that the page hands to its <audio> element. If the page offers the other sound (the
// station decodes both), it then taps that action too and writes its WAV to <out>.alt.wav.
//
//   node page.cjs <url> <password> <out.wav>
'use strict';
const fs = require('fs');
const path = require('path');
const vm = require('vm');

function fakeElement(id) {
  const listeners = {};
  const attrs = {};
  const classes = new Set();
  return {
    id,
    textContent: '',
    value: '',
    hidden: false,
    disabled: false,
    type: '',
    placeholder: '',
    style: {},
    get className() { return [...classes].join(' '); },
    set className(v) { classes.clear(); String(v).split(/\s+/).filter(Boolean).forEach((c) => classes.add(c)); },
    classList: {
      toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      contains(c) { return classes.has(c); }
    },
    setAttribute(k, v) { attrs[k] = String(v); },
    getAttribute(k) { return k in attrs ? attrs[k] : null; },
    addEventListener(ev, fn) { (listeners[ev] = listeners[ev] || []).push(fn); },
    dispatch(ev, arg) { (listeners[ev] || []).forEach((fn) => fn(arg || {})); },
    blur() {}
  };
}

async function main() {
  const [url, password, out] = process.argv.slice(2);
  const html = fs.readFileSync(path.join(__dirname, '..', 'dist', 'index.html'), 'utf8');

  // --- pull the pieces out of the HTML
  const scripts = [];
  let wasmB64 = null;
  const re = /<script([^>]*)>([\s\S]*?)<\/script>/g;
  let m;
  while ((m = re.exec(html))) {
    if (/type="application\/wasm-base64"/.test(m[1])) wasmB64 = m[2];
    else scripts.push(m[2]);
  }
  if (!wasmB64 || scripts.length !== 2) throw new Error('unexpected page structure');
  const dataT = [...html.matchAll(/data-t="(\w+)"/g)].map((x) => x[1]);
  // every tag that carries an id, with its initial `hidden` state
  const tags = [...html.matchAll(/<[a-z][^>]*\sid="([\w-]+)"[^>]*>/g)].map((x) => ({ id: x[1], hidden: /\shidden[\s>]/.test(x[0]) }));

  // --- fake browser environment
  const elements = {};
  tags.forEach((t) => { elements[t.id] = fakeElement(t.id); elements[t.id].hidden = t.hidden; });
  elements.wasm.textContent = wasmB64;
  elements.eye.setAttribute('aria-pressed', 'false');
  const tNodes = dataT.map((k) => { const e = fakeElement('t:' + k); e.setAttribute('data-t', k); return e; });
  const blobs = {};
  const played = [];
  const windowListeners = {};
  class FakeAudio {
    constructor() { this.currentTime = 0; this.volume = 0; }
    play() { played.push(this.src); return Promise.resolve(); }
    pause() {}
    removeAttribute() {}
  }
  const sandbox = {
    console,
    document: {
      documentElement: { lang: '' },
      title: '',
      getElementById: (id) => { if (!elements[id]) throw new Error('page uses unknown element #' + id); return elements[id]; },
      querySelectorAll: (sel) => { if (sel !== '[data-t]') throw new Error('unexpected selector ' + sel); return tNodes; }
    },
    location: {
      hash: url.includes('#') ? url.slice(url.indexOf('#')) : '',
      search: /\?[^#]*/.test(url) ? url.match(/\?[^#]*/)[0] : ''
    },
    navigator: { languages: ['en-US'], language: 'en-US' },
    crypto: globalThis.crypto,
    WebAssembly, TextEncoder, TextDecoder, Uint8Array, DataView, Promise, Math, String, Error, Blob,
    atob: (s) => Buffer.from(s, 'base64').toString('binary'),
    URL: {
      createObjectURL: (blob) => { const u = 'blob:test/' + Object.keys(blobs).length; blobs[u] = blob; return u; },
      revokeObjectURL: () => {}
    },
    Audio: FakeAudio,
    requestAnimationFrame: () => 0,
    cancelAnimationFrame: () => {},
    addEventListener: (ev, fn) => { windowListeners[ev] = fn; },
    setTimeout
  };
  sandbox.window = sandbox;
  sandbox.globalThis = sandbox;
  vm.createContext(sandbox);
  scripts.forEach((src, i) => vm.runInContext(src, sandbox, { filename: 'inline-script-' + i + '.js' }));

  // --- wait for the asynchronous boot (wasm instantiation)
  for (let i = 0; i < 200 && elements.play.disabled; i++) await new Promise((r) => setTimeout(r, 10));
  const report = {
    lang: sandbox.document.documentElement.lang,
    title: sandbox.document.title,
    fatal: elements.fatal.hidden ? null : elements['fatal-text'].textContent,
    ssid: elements['ssid-row'].hidden ? null : elements.ssid.textContent
  };
  if (report.fatal === null && password !== undefined) {
    // --- the user types the password and taps the button
    elements.pw.value = password;
    elements.pw.dispatch('input');
    report.note = elements.note.textContent;
    report.hint = elements.hint.textContent;
    report.disabled = elements.play.disabled;
    report.alt = elements.alt.hidden ? null : elements['alt-label'].textContent + ' · ' + elements['alt-len'].textContent;
    if (!elements.play.disabled) {
      elements.play.dispatch('click');
      report.state = elements.app.className;
      report.status = elements.status.textContent;
      if (played.length !== 1) throw new Error('the page did not start playback');
      const wav = Buffer.from(await blobs[played[0]].arrayBuffer());
      if (out) fs.writeFileSync(out, wav);
      report.bytes = wav.length;
      // tapping again replays the identical sound (enables attempt combining on the device)
      elements.play.dispatch('click'); // stop
      elements.play.dispatch('click'); // play again
      const again = Buffer.from(await blobs[played[1]].arrayBuffer());
      report.replayIdentical = Buffer.compare(wav, again) === 0;
      // a changed password must produce a fresh encryption
      elements.pw.value = password + 'x';
      elements.pw.dispatch('input');
      elements.play.dispatch('click');
      const other = Buffer.from(await blobs[played[2]].arrayBuffer());
      report.changedDiffers = Buffer.compare(wav, other) !== 0;
      if (!elements.alt.hidden) {
        // the quiet action: the other sound, at once (the typed password back first; typing
        // stops what plays)
        elements.pw.value = password;
        elements.pw.dispatch('input');
        elements.alt.dispatch('click');
        report.altState = elements.app.className;
        if (played.length !== 4) throw new Error('the other sound did not start');
        const alt = Buffer.from(await blobs[played[3]].arrayBuffer());
        if (out) fs.writeFileSync(out.replace(/\.wav$/, '') + '.alt.wav', alt);
        report.altBytes = alt.length;
        elements.play.dispatch('click'); // stop
        report.afterAlt = { hint: elements.hint.textContent, alt: elements['alt-label'].textContent + ' · ' + elements['alt-len'].textContent };
      }
    }
  }
  console.log(JSON.stringify(report));
}

main().catch((e) => {
  console.error(String(e && e.stack || e));
  process.exit(1);
});

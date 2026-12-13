// Encode a password with the built WebAssembly module, using the same glue
// code and the same call (`encodePassword`) as the page.
//
//   node encode.cjs <url> <password> <out.wav> [sample-rate] [chime|classic]
//
// Without a modem: the link's default (the chime for `?v=2`, else the classic sound).
'use strict';
const fs = require('fs');
const path = require('path');
const { createSonic } = require('../src/sonic-glue.js');

async function main() {
  const [url, password, out, rate, modemArg] = process.argv.slice(2);
  if (!url || password === undefined || !out) {
    console.error('usage: node encode.cjs <url> <password> <out.wav> [sample-rate] [chime|classic]');
    process.exit(2);
  }
  const wasm = fs.readFileSync(path.join(__dirname, '..', 'dist', 'sonic.wasm'));
  const sonic = await createSonic(wasm);
  const info = sonic.parse(url);
  const modem = modemArg || info.modems[0];
  const report = { ssid: info.ssidText, modems: info.modems, modem: modem };
  try {
    const wav = sonic.encodePassword(url, password, Number(rate) || 48000, modem);
    fs.writeFileSync(out, wav);
    report.bytes = wav.length;
    report.durationMs = sonic.durationMs(Buffer.byteLength(password, 'utf8'), modem);
  } catch (e) {
    report.error = e.code || String(e);
  }
  console.log(JSON.stringify(report));
}

main().catch((e) => {
  console.error(String(e && e.message || e));
  process.exit(1);
});

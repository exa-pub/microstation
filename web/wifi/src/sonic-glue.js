/*
 * Glue between JavaScript and the `sonic` WebAssembly module.
 *
 * Used unchanged by the page (inlined into index.html by build.sh) and by the
 * node end-to-end test, so both exercise the same call sequence.
 */
(function (root) {
  'use strict';

  var ERROR_NAMES = {
    '-1': 'no-key',
    '-2': 'bad-key',
    '-3': 'bad-ssid',
    '-10': 'password-too-long',
    '-20': 'sample-rate',
    '-30': 'modem',
    '-99': 'internal'
  };
  var MAX_PASSWORD_BYTES = 64;
  var ABI_VERSION = 2;
  // the sounds, by their code in the module
  var MODEMS = { chime: 0, classic: 1 };

  function SonicError(code) {
    var e = new Error('sonic: ' + (ERROR_NAMES[code] || 'error ' + code));
    e.name = 'SonicError';
    e.code = ERROR_NAMES[code] || 'internal';
    return e;
  }

  function utf8(text) {
    return new TextEncoder().encode(text);
  }

  function base64ToBytes(b64) {
    var bin = atob(b64.replace(/\s+/g, ''));
    var out = new Uint8Array(bin.length);
    for (var i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  }

  /**
   * The part of the page's address the module reads: the query (the station's protocol
   * version, `?v=2`) and the fragment (its key and the network). A full URL works too.
   */
  function linkOf(loc) {
    return (loc.search || '') + (loc.hash || '');
  }

  function modemCode(name) {
    if (!(name in MODEMS)) throw SonicError(-30);
    return MODEMS[name];
  }

  /**
   * Instantiate the module.
   * @param {BufferSource} wasmBytes  contents of sonic.wasm
   */
  async function createSonic(wasmBytes) {
    var result = await WebAssembly.instantiate(wasmBytes, {});
    var ex = result.instance.exports;
    if (ex.sonic_version() !== ABI_VERSION) throw new Error('sonic: unexpected wasm ABI version');

    // The memory may grow on any allocation: never keep a view across calls.
    function mem() {
      return new Uint8Array(ex.memory.buffer);
    }
    function put(bytes) {
      var p = ex.sonic_alloc(bytes.length);
      mem().set(bytes, p);
      return p;
    }

    /**
     * Parse the link from the QR code.
     * @returns {{ssid: Uint8Array, ssidText: string, modems: string[]}}  `modems`: the sounds
     *   the station understands, the default first (['chime', 'classic'], or ['classic'] for
     *   firmware before the chime)
     */
    function parse(link) {
      var f = utf8(link);
      var pf = put(f);
      var ps = ex.sonic_alloc(32);
      try {
        var n = ex.sonic_parse(pf, f.length, ps);
        if (n < 0) throw SonicError(n);
        var ssid = mem().slice(ps, ps + n);
        var mask = ex.sonic_modems(pf, f.length);
        if (mask < 0) throw SonicError(mask);
        var modems = ['chime', 'classic'].filter(function (m) { return mask & (1 << MODEMS[m]); });
        return { ssid: ssid, ssidText: new TextDecoder('utf-8').decode(ssid), modems: modems };
      } finally {
        ex.sonic_free(pf, f.length);
        ex.sonic_free(ps, 32);
      }
    }

    /**
     * Encrypt the password and synthesise the sound.
     * @param {string} link            the link from the QR code (see `linkOf`)
     * @param {Uint8Array} password    password bytes (UTF-8), 0..64
     * @param {Uint8Array} seed        32 fresh random bytes (wiped by this call)
     * @param {number} sampleRate      e.g. 48000
     * @param {string} modem           'chime' or 'classic' (one the link's station understands)
     * @returns {Uint8Array} a complete WAV file (PCM 16-bit mono)
     */
    function encode(link, password, seed, sampleRate, modem) {
      if (seed.length !== 32) throw new Error('sonic: seed must be 32 bytes');
      var code = modemCode(modem);
      var f = utf8(link);
      var pf = put(f);
      var pp = put(password);
      var ps = put(seed);
      seed.fill(0);
      try {
        var n = ex.sonic_encode(pf, f.length, pp, password.length, ps, sampleRate, code);
        if (n < 0) throw SonicError(n);
        var p = ex.sonic_out_ptr();
        return mem().slice(p, p + n);
      } finally {
        // sonic_free wipes the buffers (password, seed) before releasing them
        ex.sonic_free(pf, f.length);
        ex.sonic_free(pp, password.length);
        ex.sonic_free(ps, 32);
      }
    }

    /**
     * What the page calls when the user presses "play": draws the ephemeral
     * key from the platform CSPRNG and returns the WAV to play.
     */
    function encodePassword(link, passwordText, sampleRate, modem) {
      var pw = utf8(passwordText);
      if (pw.length > MAX_PASSWORD_BYTES) throw SonicError(-10);
      var seed = new Uint8Array(32);
      root.crypto.getRandomValues(seed);
      try {
        return encode(link, pw, seed, sampleRate || 48000, modem);
      } finally {
        pw.fill(0);
        seed.fill(0);
      }
    }

    return {
      parse: parse,
      encode: encode,
      encodePassword: encodePassword,
      /** Duration of `modem`'s sound in ms for a password of `byteLength` bytes. */
      durationMs: function (byteLength, modem) {
        return ex.sonic_duration_ms(byteLength, modemCode(modem));
      }
    };
  }

  var api = {
    createSonic: createSonic,
    base64ToBytes: base64ToBytes,
    linkOf: linkOf,
    utf8: utf8,
    MAX_PASSWORD_BYTES: MAX_PASSWORD_BYTES
  };
  root.Sonic = api;
  if (typeof module === 'object' && module.exports) module.exports = api;
})(typeof globalThis !== 'undefined' ? globalThis : this);

// The station on the serial port, through esptool-js: connect into the ROM bootloader, read what
// is cheap (chip, MAC, flash size, installed firmware), write a merged image at 0x0, restart.
//
// The connection is ours rather than esptool-js's `main()`: every step has a time limit, each
// reset strategy and sync attempt is logged, and a port that the operating system re-creates
// (the ESP32-S3's USB re-enumerates when its firmware starts) is picked up again.
import { ESPError, ESPLoader, Transport } from '../vendor/esptool-js-0.7.1/esptool.js';
import { isUsbJtag } from './boards.js';
import { md5Hex } from './md5.js';
import {
  PARTITION_TABLE, activeSlot, bootLayout, maskMac, maskMacs, parseAppDesc, parsePartitions, settingsAt,
} from './image.js';

// The bridge of the Core2 runs at 921600 baud; on the chip's own USB port the rate means nothing,
// and keeping the ROM's rate spares the port a close and reopen.
const FAST_BAUD = 921600;
const ROM_BAUD = 115200;

// RTC_CNTL_OPTION1_REG (on the P4 LP_SYSTEM_REG_SYS_CTRL_REG) and its FORCE_DOWNLOAD_BOOT bit.
// Entering the ROM loader through the USB Serial/JTAG port can leave it set, and then every reset
// boots into download mode again. esptool clears it before its hard reset; esptool-js does not.
const FORCE_DOWNLOAD_BOOT = { 'ESP32-S3': [0x6000812c, 0x1], 'ESP32-P4': [0x50110008, 0x4] };

const SYNC_TRIES = 5; // per reset strategy, as esptool
const READ_BUFFER = 64 * 1024;
const INSTALLED_BUDGET = 3000; // ms for reading the installed firmware's version
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const now = () => (typeof performance !== 'undefined' ? performance.now() : Date.now());

/** What went wrong, for the page to explain: `code` is one of the keys of app.js's ERRORS. */
export class FlashError extends Error {
  constructor(code, detail) {
    super(detail || code);
    this.code = code;
  }
}

class Timeout extends Error {}

function withTimeout(promise, ms, what) {
  let timer;
  return Promise.race([
    promise,
    new Promise((_, reject) => { timer = setTimeout(() => reject(new Timeout(`${what}: no answer in ${ms} ms`)), ms); }),
  ]).finally(() => clearTimeout(timer));
}

const isLostError = (e) => /lost|disconnected|NetworkError|not open|closed/i.test(String((e && (e.name + ' ' + e.message)) || e));

/**
 * A SerialPort as esptool-js sees it, with limits: opening, writing, changing the control lines
 * and closing never wait for ever (a USB port whose device stopped reading blocks writes), and
 * every control-line change is logged.
 */
class GuardedPort {
  constructor(port, log) {
    this.port = port;
    this.log = log;
    this.writer = null;
    this.writable = null;
    this.limitWrites = true;
    this.trace = null; // collects line changes while a reset runs
  }

  getInfo() { return this.port.getInfo ? this.port.getInfo() : {}; }

  get readable() { return this.port.readable; }

  async open(options) {
    // Web Serial buffers 255 bytes unless told otherwise (esptool-js does not): too little for
    // the bursts of the ESP32-S3's own USB
    await withTimeout(this.port.open({ ...options, bufferSize: READ_BUFFER }), 4000, 'opening the port');
    this.writer = this.port.writable.getWriter();
    const writer = this.writer;
    // what esptool-js uses of a WritableStream; while connecting, a write that the board does
    // not take (its firmware does not read) gives up instead of waiting for ever. Afterwards
    // writes may take long (the stub erases flash while it receives) and esptool-js's own
    // timeouts apply: giving up there would make it send a block twice.
    this.writable = {
      locked: false,
      getWriter: () => ({
        write: (chunk) => (this.limitWrites ? withTimeout(writer.write(chunk), 2000, 'the board did not take data') : writer.write(chunk)),
        releaseLock() {},
        close: async () => {},
      }),
    };
  }

  async setSignals(s) {
    const parts = [];
    if (s.dataTerminalReady !== undefined) parts.push(`DTR${+!!s.dataTerminalReady}`);
    if (s.requestToSend !== undefined) parts.push(`RTS${+!!s.requestToSend}`);
    if (this.trace) this.trace.push(parts.join('+'));
    else this.log(`  lines ${parts.join(' ')}`);
    const clean = {};
    if (s.dataTerminalReady !== undefined) clean.dataTerminalReady = !!s.dataTerminalReady;
    if (s.requestToSend !== undefined) clean.requestToSend = !!s.requestToSend;
    await withTimeout(this.port.setSignals(clean), 1500, 'setting the control lines');
  }

  async close() {
    const w = this.writer;
    this.writer = null;
    this.writable = null;
    if (w) {
      try { await withTimeout(w.abort(), 1000, 'aborting the writes'); } catch { /* stuck or gone */ }
      try { w.releaseLock(); } catch { /* released */ }
    }
    try {
      await withTimeout(this.port.close(), 2000, 'closing the port');
    } catch (e) {
      this.log(`Closing the port: ${e.message || e}`);
    }
  }
}

export class Station {
  /**
   * @param port a Web Serial SerialPort
   * @param log (line) => void
   * @param serial navigator.serial, to find the port again after the device re-enumerates
   */
  constructor(port, log, serial = null) {
    this.port = port;
    this.log = (s) => log(maskMacs(s));
    this.serial = serial;
    this.info = port.getInfo ? port.getInfo() : {};
    this.usbJtag = isUsbJtag(this.info);
    this.loader = null;
    this.transport = null;
    this.gport = null;
  }

  /**
   * Open the port, bring the chip into its ROM loader, start the stub; returns what was read.
   * `reset: false` skips the reset (the board waits in download mode already, BOOT held).
   */
  async connect({ reset = true, readInstalled = true } = {}) {
    const t0 = now();
    const vidpid = `${hex4(this.info.usbVendorId)}:${hex4(this.info.usbProductId)}`;
    this.log(`Port USB ${vidpid}${this.usbJtag ? ' (the chip\'s own USB Serial/JTAG)' : ' (USB-UART bridge)'}`);
    const plan = !reset ? ['none', 'none']
      : this.usbJtag ? ['usbJtag', 'usbJtag', 'classic', 'none']
        : ['classic', 'classicLong', 'usbJtag', 'none'];
    try {
      await this.open();
      let synced = false;
      for (let i = 0; i < plan.length && !synced; i++) {
        synced = await this.attempt(plan[i], i + 1, plan.length);
      }
      if (!synced) throw new FlashError('noAnswer', `no answer from the ROM loader after ${plan.length} attempts (${Math.round(now() - t0)} ms)`);
      this.log(`In the ROM loader after ${Math.round(now() - t0)} ms`);
      this.gport.limitWrites = false;
      const out = await this.identify();
      if (readInstalled) {
        try {
          out.installed = await withTimeout(this.readInstalled(), INSTALLED_BUDGET, 'reading the installed firmware');
        } catch (e) {
          // the stub may still be in the middle of the read: start over without it
          this.log(`Reading the installed firmware failed (${e.message || e}); connecting again without it`);
          await this.close();
          const again = await this.connect({ reset, readInstalled: false });
          return { ...again, installed: null };
        }
      }
      this.log(`Connected in ${Math.round(now() - t0)} ms`);
      return out;
    } catch (e) {
      await this.close();
      if (e instanceof FlashError) throw e;
      const msg = String((e && e.message) || e);
      if (!this.opened && /opening the port|Failed to open|already open|NetworkError|InvalidState/i.test(msg)) throw new FlashError('busy', msg);
      throw new FlashError('noAnswer', msg);
    }
  }

  async open() {
    this.gport = new GuardedPort(this.port, this.log);
    this.transport = new Transport(this.gport, false);
    this.loader = new ESPLoader({
      transport: this.transport,
      baudrate: this.usbJtag ? ROM_BAUD : FAST_BAUD,
      romBaudrate: ROM_BAUD,
      terminal: { clean() {}, writeLine: (s) => this.log(s), write: (s) => this.log(s) },
    });
    this.opened = false;
    this.gport.limitWrites = true;
    await this.transport.connect(ROM_BAUD);
    this.opened = true;
    this.lost = false;
    if (this.serial && this.serial.addEventListener && !this.onLost) {
      this.onLost = (e) => { if (e.target === this.port) this.lost = true; };
      this.serial.addEventListener('disconnect', this.onLost);
    }
    this.transport.readLoop();
    this.log(`Port open at ${ROM_BAUD} baud, read buffer ${READ_BUFFER / 1024} KiB`);
  }

  /** One reset strategy, then a few sync attempts. True when the ROM loader answered. */
  async attempt(strategy, n, of) {
    this.log(`Attempt ${n}/${of}: ${{ usbJtag: 'USB Serial/JTAG reset', classic: 'classic reset (EN and IO0)', classicLong: 'classic reset, longer', none: 'no reset' }[strategy]}`);
    try {
      await this.reset(strategy);
    } catch (e) {
      this.log(`  reset failed: ${e.message || e}`);
      if (!(await this.recover())) return false;
    }
    // what the board printed after the reset: boot messages, or the firmware's log
    await sleep(strategy === 'none' ? 20 : 120);
    const seen = this.transport.peek();
    if (seen.length) this.log(`  board said (${seen.length} bytes): ${printable(seen)}`);
    for (let k = 1; k <= SYNC_TRIES; k++) {
      this.transport.flushInput();
      const t = now();
      try {
        await withTimeout(this.loader.sync(), 2500, 'sync');
        this.log(`  sync ${k}: answer after ${Math.round(now() - t)} ms`);
        return true;
      } catch (e) {
        const why = /stream stopped|No serial data/i.test(e.message) ? 'no answer' : (e.message || String(e));
        this.log(`  sync ${k}: ${why} (${Math.round(now() - t)} ms)`);
        if (isLostError(e) || this.portLost()) {
          if (!(await this.recover())) return false;
        } else if (e instanceof Timeout) {
          // a write that never completes: the board does not read, the next reset may help
          return false;
        }
      }
    }
    return false;
  }

  /** esptool's reset sequences, one control line per call, in its order and timing. */
  async reset(strategy) {
    const t = this.transport;
    const g = this.gport;
    g.trace = [];
    const wait = async (ms) => { g.trace.push(`(${ms} ms)`); await sleep(ms); };
    // esptool's _setRTS: RTS, then DTR again (some drivers send RTS only with a DTR change)
    const rts = async (v) => { await t.device.setSignals({ requestToSend: v }); await t.device.setSignals({ dataTerminalReady: t._DTR_state }); };
    const dtr = async (v) => { t._DTR_state = v; await t.device.setSignals({ dataTerminalReady: v }); };
    try {
      if (strategy === 'usbJtag') {
        await rts(false); await dtr(false); // idle
        await wait(100);
        await dtr(true); await rts(false); // IO0 low
        await wait(100);
        await rts(true); await dtr(false); await rts(true); // reset, through (1,1)
        await wait(100);
        await dtr(false); await rts(false); // out of reset
      } else if (strategy === 'classic' || strategy === 'classicLong') {
        await dtr(false); await rts(true); // EN low
        await wait(100);
        await dtr(true); await rts(false); // EN high, IO0 low
        await wait(strategy === 'classic' ? 50 : 550);
        await dtr(false); // IO0 high
      }
    } finally {
      if (g.trace.length) this.log(`  lines ${g.trace.join(' ')}`);
      g.trace = null;
    }
  }

  portLost() {
    const p = this.port;
    return this.lost || !p.readable;
  }

  /**
   * The port is gone (the device re-enumerated after a reset into its firmware): find the same
   * device again among the permitted ports, open it and go on. False when it does not come back.
   */
  async recover() {
    if (!this.serial || !this.serial.getPorts) return false;
    this.log('  the port went away: waiting for the device to come back');
    const old = this.port;
    await this.close();
    const until = now() + 6000;
    while (now() < until) {
      const ports = (await this.serial.getPorts()).filter((p) => p !== old && sameDevice(p, this.info));
      if (ports.length === 1) {
        this.port = ports[0];
        this.log('  found it again: reopening');
        try {
          await this.open();
          return true;
        } catch (e) {
          this.log(`  reopening failed: ${e.message || e}`);
          return false;
        }
      }
      await sleep(250);
    }
    this.log('  the device did not come back');
    return false;
  }

  async identify() {
    const L = this.loader;
    let chip;
    try {
      chip = await withTimeout(L.identifyChip(), 5000, 'reading the chip id');
    } catch (e) {
      if (!(e instanceof ESPError) && !(e instanceof Timeout)) throw e;
      this.log(`Chip id: ${e.message}; reading the magic register instead`);
      chip = await withTimeout(L.identifyChipByMagic(), 5000, 'reading the chip magic');
    }
    L.applyDetectedChip(chip);
    const out = { chipName: chip.CHIP_NAME, chip: null, mac: '', flashBytes: 0, revision: 0, installed: null };
    try { out.chip = await withTimeout(chip.getChipDescription(L), 5000, 'chip description'); } catch { /* optional */ }
    this.log(`Chip is ${out.chip || chip.CHIP_NAME}`);
    try { out.mac = maskMac(await withTimeout(chip.readMac(L), 5000, 'MAC')); } catch { /* optional */ }
    // (esptool's number, 301 for v3.1; the page needs the ESP32-P4's)
    try { out.revision = await withTimeout(chip.getChipRevision(L), 5000, 'revision'); } catch { /* optional */ }
    if (chip.postConnect) await withTimeout(chip.postConnect(L), 5000, 'post-connect');
    await withTimeout(L.runStub(), 20000, 'starting the flasher stub');
    if (L.romBaudrate !== L.baudrate) await withTimeout(L.changeBaud(), 20000, 'changing the baud rate');
    try {
      const size = /^(\d+)MB$/.exec(await withTimeout(L.detectFlashSize(), 5000, 'flash size'));
      if (size) out.flashBytes = size[1] * 1024 * 1024;
    } catch { /* 0: unknown */ }
    return out;
  }

  /**
   * Read flash through the stub, then take the MD5 digest the stub sends after the data and
   * check it, as esptool does. esptool-js returns before the digest: a command sent before it
   * arrives can be lost (seen with the ESP32 stub behind the Core2's bridge).
   */
  async readFlash(addr, size) {
    const data = await this.loader.readFlash(addr, size);
    const digest = await this.loader.transport.read(3000);
    const hex = Array.from(digest, (x) => x.toString(16).padStart(2, '0')).join('');
    if (hex !== md5Hex(data)) throw new Error(`read of 0x${addr.toString(16)}: digest mismatch`);
    return data;
  }

  /**
   * The application the bootloader would start: {app: {project, version, date} or null, slot:
   * its partition label or null, settingsAt: where its settings start or null}. Null when the
   * flash holds no partition table.
   */
  async readInstalled() {
    const table = await this.readFlash(PARTITION_TABLE, 0x1c0); // 14 entries: ours have 8

    const parts = parsePartitions(table);
    const layout = bootLayout(parts);
    if (!layout) return null;
    let slot = 0;
    if (layout.otadata !== null && layout.slots.length === 2) {
      const e0 = await this.readFlash(layout.otadata, 32);
      const e1 = await this.readFlash(layout.otadata + 0x1000, 32);
      slot = activeSlot(e0, e1);
    }
    const part = layout.slots[slot];
    return { app: parseAppDesc(await this.readFlash(part.offset, 0x120)), slot: part.label, settingsAt: settingsAt(parts) };
  }

  /** The chip as esptool-js knows it (CHIP_NAME, BOOTLOADER_FLASH_OFFSET, IMAGE_CHIP_ID). */
  get chip() {
    return this.loader && this.loader.chip;
  }

  /**
   * Write a merged image at 0x0, optionally after erasing the whole flash. Progress:
   * onProgress(phase, fraction) with phase 'erase' or 'write'.
   */
  async install(image, { erase, onProgress }) {
    if (erase) {
      onProgress('erase', null);
      await this.loader.eraseFlash();
    }
    onProgress('write', 0);
    await this.loader.writeFlash({
      fileArray: [{ data: image, address: 0 }],
      flashMode: 'keep',
      flashFreq: 'keep',
      flashSize: 'keep',
      eraseAll: false,
      compress: true,
      reportProgress: (_i, written, total) => onProgress('write', total ? written / total : 0),
      calculateMD5Hash: md5Hex,
    });
  }

  /**
   * Restart into the firmware as esptool's hard reset does: RTS pulses EN (or, on the USB
   * Serial/JTAG port, asks the chip for a reset) with DTR released, so the strapping selects
   * the normal boot. Then close the port.
   */
  async restart() {
    if (!this.transport) return;
    try {
      const force = this.chip && FORCE_DOWNLOAD_BOOT[this.chip.CHIP_NAME];
      if (force) {
        try {
          await withTimeout(this.loader.writeReg(force[0], 0, force[1]), 3000, 'clearing the forced download boot');
        } catch (e) {
          this.log('Clearing the forced download boot failed: ' + (e.message || e));
        }
      }
      this.log('Hard reset: RTS pulse with DTR released');
      const d = this.transport.device;
      await d.setSignals({ dataTerminalReady: false });
      await d.setSignals({ requestToSend: true });
      await d.setSignals({ dataTerminalReady: false });
      await sleep(100);
      await d.setSignals({ requestToSend: false });
      await d.setSignals({ dataTerminalReady: false });
      await sleep(50);
    } catch (e) {
      this.log('Hard reset: ' + (e.message || e));
    } finally {
      await this.close();
    }
  }

  async close() {
    const t = this.transport;
    const g = this.gport;
    if (this.onLost && this.serial.removeEventListener) this.serial.removeEventListener('disconnect', this.onLost);
    this.onLost = null;
    this.transport = null;
    this.gport = null;
    if (!t) return;
    try {
      if (t.reader) await withTimeout(t.reader.cancel(), 1000, 'stopping the reader');
    } catch { /* gone */ }
    await g.close();
  }
}

function sameDevice(p, info) {
  const i = p.getInfo ? p.getInfo() : {};
  return i.usbVendorId === info.usbVendorId && i.usbProductId === info.usbProductId;
}

function hex4(n) {
  return n == null ? '????' : n.toString(16).padStart(4, '0');
}

/** Up to 160 characters of what the board sent, readable. */
function printable(bytes) {
  let s = '';
  for (const b of bytes.subarray(0, 400)) s += b >= 32 && b < 127 ? String.fromCharCode(b) : b === 10 ? ' | ' : '·';
  s = s.replace(/·+/g, '·').replace(/\s+/g, ' ').trim();
  return s.length > 160 ? s.slice(0, 160) + '…' : s;
}

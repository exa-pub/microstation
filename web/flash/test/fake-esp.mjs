// A fake station behind a Web Serial port, for the tests (Node and the browser): the ROM loader
// and the flasher stub as far as esptool-js uses them, the reset wiring of each board, and the
// flash. It records the boots, so a test sees where a reset sequence left the chip.
//
// Reset wiring:
// - classic (Core2: USB-UART bridge, two transistors): EN is low while RTS=1 and DTR=0, IO0 is
//   low while DTR=1 and RTS=0; the chip starts 3 ms after EN is released (its RC delay), into
//   the ROM loader if IO0 is low then.
// - usbJtag (the S3's and the P4's own USB port): DTR=1 with RTS=0 arms download mode; RTS=1 with DTR=0
//   resets, into the loader if armed. Entering the loader this way sets FORCE_DOWNLOAD_BOOT,
//   and while that bit is set every reset ends in the loader again (the download-mode loop).
import { md5Hex } from '../public/js/md5.js';

export const CHIPS = {
  esp32: {
    name: 'ESP32', usb: { usbVendorId: 0x1a86, usbProductId: 0x55d4 }, wiring: 'classic',
    magic: 0x00f01d83, chipId: null, romStatus: 4, spiBase: 0x3ff42000, w0: 0x80,
    flashId: 0x184046, flashBytes: 16 << 20,
    regs: { 0x3ff5a004: 0x00001234, 0x3ff5a008: 0x00000200, 0x3ff40014: 347 }, // MAC 02:00:00:00:12:34
  },
  esp32s3: {
    name: 'ESP32-S3', usb: { usbVendorId: 0x303a, usbProductId: 0x1001 }, wiring: 'usbJtag',
    magic: 0x9, chipId: 9, romStatus: 2, spiBase: 0x60002000, w0: 0x58,
    flashId: 0x1740c8, flashBytes: 8 << 20, forceDownloadReg: 0x6000812c, forceDownloadBit: 1,
    regs: { 0x60007044: 0x0000ea38, 0x60007048: 0x00000200 }, // MAC 02:00:00:00:EA:38
  },
  esp32p4: {
    name: 'ESP32-P4', usb: { usbVendorId: 0x303a, usbProductId: 0x1001 }, wiring: 'usbJtag',
    magic: 0x0, chipId: 18, romStatus: 2, spiBase: 0x5008d000, w0: 0x58,
    flashId: 0x184046, flashBytes: 16 << 20, forceDownloadReg: 0x50110008, forceDownloadBit: 4,
    regs: { 0x5012d044: 0x00004b04, 0x5012d048: 0x00000200, 0x5012d04c: 0x31 }, // MAC …:4B:04, revision v3.1
    revisionReg: 0x5012d04c,
  },
};

const CHIP_DETECT_MAGIC = 0x40001000;
const u32 = (b, o) => (b[o] | (b[o + 1] << 8) | (b[o + 2] << 16) | (b[o + 3] << 24)) >>> 0;
const le32 = (v) => [v & 0xff, (v >>> 8) & 0xff, (v >>> 16) & 0xff, (v >>> 24) & 0xff];
const tick = (ms = 0) => new Promise((r) => setTimeout(r, ms));

function slip(bytes) {
  const out = [0xc0];
  for (const b of bytes) {
    if (b === 0xc0) out.push(0xdb, 0xdc);
    else if (b === 0xdb) out.push(0xdb, 0xdd);
    else out.push(b);
  }
  out.push(0xc0);
  return new Uint8Array(out);
}

async function inflate(chunks) {
  const stream = new Blob(chunks).stream().pipeThrough(new DecompressionStream('deflate'));
  return new Uint8Array(await new Response(stream).arrayBuffer());
}

export class FakeDevice {
  /**
   * @param chip a key of CHIPS; flash: initial contents (Uint8Array of the chip's flash size);
   * silent: the loader never answers; blockDelay: ms per written block; revision: the
   * ESP32-P4's, 103 for v1.3
   */
  constructor({ chip, flash, silent = false, blockDelay = 0, revision = null }) {
    this.c = CHIPS[chip];
    if (flash) this.c = { ...this.c, flashBytes: flash.length, flashId: (this.c.flashId & 0xffff) | (Math.log2(flash.length) << 16) };
    if (revision !== null) this.c = { ...this.c, regs: { ...this.c.regs, [this.c.revisionReg]: (Math.floor(revision / 100) << 4) | (revision % 100) } };
    this.flash = flash || new Uint8Array(this.c.flashBytes).fill(0xff);
    this.silent = silent;
    this.blockDelay = blockDelay;
    this.mode = 'app';
    this.boots = [];
    this.regWrites = [];
    this.lines = { dtr: false, rts: false };
    this.armed = false;
    this.forceDownload = false;
    this.regs = new Map();
    this.out = null; // (bytes) => void while the port is open
    this.queue = Promise.resolve();
    this.rx = [];
    this.inPacket = false;
    this.escape = false;
    this.defl = null;
    this.blocks = 0;
    this.pauseAtBlock = null;
    this.loseReadBytes = 0; // flash reads that lose data on the way (the host waits in vain)
    this.paused = null; // {resume} while held at pauseAtBlock
  }

  // ---- reset wiring

  setLines(next) {
    const prev = { ...this.lines };
    this.lines = { ...next };
    if (this.c.wiring === 'classic') {
      const enLow = (l) => l.rts && !l.dtr;
      const io0Low = (l) => l.dtr && !l.rts;
      // EN rises through an RC network: the chip samples IO0 a few milliseconds after release
      if (enLow(this.lines)) { this.mode = 'reset'; clearTimeout(this.enTimer); this.enTimer = null; }
      else if (enLow(prev)) this.enTimer = setTimeout(() => { this.enTimer = null; this.boot(io0Low(this.lines) ? 'rom' : 'app'); }, 3);
    } else {
      if (this.lines.dtr && !this.lines.rts) this.armed = true;
      const resetNow = this.lines.rts && !this.lines.dtr;
      const resetBefore = prev.rts && !prev.dtr;
      if (resetNow && !resetBefore) {
        const viaUsb = this.armed;
        this.armed = false;
        if (viaUsb) this.forceDownload = true;
        this.boot(viaUsb || this.forceDownload ? 'rom' : 'app');
      }
    }
  }

  boot(mode) {
    this.mode = mode;
    this.boots.push(mode);
    if (this.onBoot) this.onBoot(mode);
    this.defl = null;
    this.regs = new Map(Object.entries(this.c.regs).map(([k, v]) => [Number(k), v]));
    if (this.c.forceDownloadReg) this.regs.set(this.c.forceDownloadReg, this.forceDownload ? this.c.forceDownloadBit : 0);
    this.send(new TextEncoder().encode(mode === 'rom'
      ? 'ESP-ROM\r\nboot:0x23 (DOWNLOAD)\r\nwaiting for download\r\n'
      : 'ESP-ROM\r\nboot:0x8 (SPI_FAST_FLASH_BOOT)\r\nI (31) boot: ESP-IDF 2nd stage bootloader\r\n'));
  }

  // ---- the wire

  send(bytes) {
    if (this.out) this.out(bytes);
  }

  receive(bytes) {
    for (const b of bytes) {
      if (b === 0xc0) {
        if (this.inPacket && this.rx.length) {
          const p = new Uint8Array(this.rx);
          this.queue = this.queue.then(() => this.packet(p)).catch((e) => console.error('fake device:', e));
          this.rx = [];
        }
        this.inPacket = true;
        continue;
      }
      if (!this.inPacket) continue;
      if (this.escape) {
        this.rx.push(b === 0xdc ? 0xc0 : 0xdb);
        this.escape = false;
      } else if (b === 0xdb) this.escape = true;
      else this.rx.push(b);
    }
  }

  reply(op, val, body) {
    this.send(slip([0x01, op, body.length & 0xff, body.length >> 8, ...le32(val), ...body]));
  }

  status(ok = true) {
    const n = this.mode === 'stub' ? 2 : this.c.romStatus;
    const s = new Array(n).fill(0);
    if (!ok) { s[0] = 1; s[1] = 5; }
    return s;
  }

  // ---- commands

  async packet(p) {
    if (p.length < 8 || p[0] !== 0x00) return; // flash read acknowledgements and noise
    if ((this.mode !== 'rom' && this.mode !== 'stub') || this.silent) return;
    await tick();
    const op = p[1];
    const data = p.subarray(8, 8 + (p[2] | (p[3] << 8)));
    const stub = this.mode === 'stub';
    switch (op) {
      case 0x08: // SYNC
        for (let i = 0; i < 8; i++) this.reply(op, stub ? 0 : 0x20120707, this.status());
        return;
      case 0x0a: // READ_REG
        return this.reply(op, this.regs.get(u32(data, 0)) ?? (u32(data, 0) === CHIP_DETECT_MAGIC ? this.c.magic : 0), this.status());
      case 0x09: // WRITE_REG
        for (let i = 0; i + 16 <= data.length; i += 16) this.writeReg(u32(data, i), u32(data, i + 4), u32(data, i + 8));
        return this.reply(op, 0, this.status());
      case 0x14: // GET_SECURITY_INFO
        // (the ESP32's ROM does not know the command: it answers "invalid message" without the op)
        if (this.c.chipId === null) return this.reply(0x00, 0, this.status(false));
        return this.reply(op, 0, [...new Array(12).fill(0), ...le32(this.c.chipId), ...le32(1), ...this.status()]);
      case 0x05: case 0x07: case 0x0d: case 0x0b: case 0xd1: // MEM_BEGIN, MEM_DATA, SPI_ATTACH, SPI_SET_PARAMS, ERASE_REGION
        return this.reply(op, 0, this.status());
      case 0x06: // MEM_END: the stub starts
        this.reply(op, 0, this.status());
        if (!stub) {
          this.mode = 'stub';
          this.send(slip([...new TextEncoder().encode('OHAI')]));
        }
        return;
      case 0x0f: // CHANGE_BAUDRATE
        return this.reply(op, 0, this.status());
      case 0x10: // FLASH_DEFL_BEGIN
        this.defl = { size: u32(data, 0), offset: u32(data, 12), chunks: [] };
        return this.reply(op, 0, this.status());
      case 0x11: { // FLASH_DEFL_DATA
        const n = u32(data, 0);
        this.defl.chunks.push(data.slice(16, 16 + n));
        this.blocks++;
        if (this.pauseAtBlock !== null && this.blocks === this.pauseAtBlock) {
          await new Promise((resume) => { this.paused = { resume }; });
          this.paused = null;
        }
        if (this.blockDelay) await tick(this.blockDelay);
        return this.reply(op, 0, this.status());
      }
      case 0x12: { // FLASH_DEFL_END
        const d = this.defl;
        const bytes = await inflate(d.chunks);
        this.flash.fill(0xff, d.offset, d.offset + Math.ceil(d.size / 4096) * 4096);
        this.flash.set(bytes.subarray(0, d.size), d.offset);
        this.defl = null;
        return this.reply(op, 0, this.status());
      }
      case 0x13: { // SPI_FLASH_MD5
        const hex = md5Hex(this.flash.subarray(u32(data, 0), u32(data, 0) + u32(data, 4)));
        const body = stub ? hex.match(/../g).map((h) => parseInt(h, 16)) : [...new TextEncoder().encode(hex)];
        return this.reply(op, 0, [...body, ...this.status()]);
      }
      case 0xd0: // ERASE_FLASH
        await tick(20);
        this.flash.fill(0xff);
        return this.reply(op, 0, this.status());
      case 0xd2: { // READ_FLASH: data packets, then the MD5 digest
        const addr = u32(data, 0), size = u32(data, 4), block = u32(data, 8);
        this.reply(op, 0, this.status());
        const bytes = this.flash.slice(addr, addr + size);
        if (this.loseReadBytes > 0) { this.loseReadBytes--; this.reply(op, 0, []); } // models a lost byte: the read stalls
        for (let at = 0; at < size; at += block) {
          await tick();
          this.send(slip(bytes.subarray(at, Math.min(size, at + block))));
        }
        await tick(5); // the digest comes late (it did on the bench)
        this.send(slip(md5Hex(bytes).match(/../g).map((h) => parseInt(h, 16))));
        return;
      }
      default:
        return this.reply(op, 0, this.status(false));
    }
  }

  writeReg(addr, value, mask) {
    this.regWrites.push({ addr, value, mask });
    const old = this.regs.get(addr) || 0;
    this.regs.set(addr, ((old & ~mask) | (value & mask)) >>> 0);
    if (addr === this.c.forceDownloadReg) this.forceDownload = !!(this.regs.get(addr) & this.c.forceDownloadBit);
    if (addr === this.c.spiBase && value & (1 << 18)) {
      this.regs.set(this.c.spiBase, 0); // the command is done at once
      this.regs.set(this.c.spiBase + this.c.w0, this.c.flashId);
    }
  }
}

/**
 * A Web Serial SerialPort in front of a FakeDevice. Options:
 * - busy: another program holds it (open fails);
 * - macOpen: opening raises RTS before DTR, as a host may: the chip resets into its firmware;
 * - reenumerate: the firmware's start re-creates the USB device: this port is lost and a new one
 *   for the same device appears in `serial` (a FakeSerial);
 * - stallInApp: writes never complete while the firmware runs (it does not read the port);
 * - bursty: what the board sends arrives in odd pieces of 1 to 1500 bytes.
 */
export class FakePort {
  constructor(device, opts = {}) {
    this.device = device;
    this.opts = opts;
    this.busy = !!opts.busy;
    this.serial = opts.serial || null;
    this.isOpen = false;
    this.lost = false;
    this._readable = null;
    this._ctl = null;
    this.writable = null;
    this.loseTimer = null;
    device.onBoot = (mode) => {
      if (mode === 'rom') { clearTimeout(this.loseTimer); this.loseTimer = null; }
      if (mode === 'app' && this.opts.reenumerate && !this.lost && this.serial) this.loseTimer = setTimeout(() => this.lose(), 150);
    };
  }

  getInfo() {
    return { ...this.device.c.usb };
  }

  async open() {
    if (this.lost) throw new DOMException('The device has been lost.', 'NetworkError');
    if (this.busy) throw new DOMException('Failed to open serial port.', 'NetworkError');
    if (this.isOpen) throw new DOMException('The port is already open.', 'InvalidStateError');
    this.isOpen = true;
    if (this.opts.bursty) {
      // bytes arrive in odd pieces, some far larger than 255, in separate tasks, in order
      let chain = Promise.resolve();
      let seed = 7;
      this.device.out = (bytes) => {
        const copy = bytes.slice();
        chain = chain.then(async () => {
          for (let at = 0; at < copy.length;) {
            seed = (seed * 48271) % 2147483647;
            const n = 1 + (seed % 1500);
            if (this._ctl) this._ctl.enqueue(copy.slice(at, at + n));
            at += n;
            await tick();
          }
        });
      };
    } else {
      this.device.out = (bytes) => { if (this._ctl) this._ctl.enqueue(bytes.slice()); };
    }
    const stall = () => this.opts.stallInApp && this.device.mode === 'app';
    this.writable = new WritableStream({
      write: (chunk) => (stall() || this.lost ? new Promise(() => {}) : this.device.receive(chunk)),
    });
    if (this.opts.macOpen) this.device.setLines({ dtr: false, rts: true });
    this.device.setLines({ dtr: true, rts: true }); // the host raises both at open
  }

  get readable() {
    if (!this.isOpen || this.lost) return null;
    if (!this._readable) {
      this._readable = new ReadableStream({
        start: (c) => { this._ctl = c; },
        cancel: () => { this._ctl = null; this._readable = null; },
      });
    }
    return this._readable;
  }

  async setSignals({ dataTerminalReady, requestToSend }) {
    if (this.lost) throw new DOMException('The device has been lost.', 'NetworkError');
    if (!this.isOpen) throw new DOMException('The port is closed.', 'InvalidStateError');
    const l = { ...this.device.lines };
    if (dataTerminalReady !== undefined) l.dtr = !!dataTerminalReady;
    if (requestToSend !== undefined) l.rts = !!requestToSend;
    this.device.setLines(l);
  }

  async close() {
    if (!this.isOpen) throw new DOMException('The port is already closed.', 'InvalidStateError');
    this.isOpen = false;
    this.device.out = null;
    if (this._ctl) try { this._ctl.close(); } catch { /* cancelled */ }
    this._ctl = null;
    this._readable = null;
    this.writable = null;
    if (!this.lost) this.device.setLines({ dtr: false, rts: false }); // the host drops both at close
  }

  /** The USB device went away; a new port for it shows up shortly. */
  lose() {
    this.lost = true;
    this.device.out = null;
    if (this._ctl) try { this._ctl.error(new DOMException('The device has been lost.', 'NetworkError')); } catch { /* closed */ }
    this._ctl = null;
    this._readable = null;
    const serial = this.serial;
    serial.remove(this);
    setTimeout(() => serial.add(new FakePort(this.device, { ...this.opts, macOpen: this.opts.macOpen })), 300);
  }

  addEventListener() {}
  removeEventListener() {}
}

/** navigator.serial for the fake ports: getPorts and the connect and disconnect events. */
export class FakeSerial {
  constructor() {
    this.ports = [];
    this.listeners = { connect: [], disconnect: [] };
  }

  add(port) {
    port.serial = this;
    this.ports.push(port);
    for (const l of this.listeners.connect) l({ type: 'connect', target: port });
  }

  remove(port) {
    this.ports = this.ports.filter((p) => p !== port);
    for (const l of this.listeners.disconnect) l({ type: 'disconnect', target: port });
  }

  async getPorts() { return [...this.ports]; }

  addEventListener(type, fn) { (this.listeners[type] ||= []).push(fn); }

  removeEventListener(type, fn) { this.listeners[type] = (this.listeners[type] || []).filter((f) => f !== fn); }
}

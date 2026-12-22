// The boards MicroStation runs on: the generated list (board-data.js) with what only this page
// needs. `id` is the firmware's board id (BoardCaps.id) and the prefix of its release images;
// `chip` is what esptool-js reports as CHIP_NAME.
import { BOARD_DATA } from './board-data.js';

const DOCS = 'https://github.com/exa-pub/microstation/blob/main/docs/install/';
const MB = 1024 * 1024;

// `minRevision`: the images need this silicon (esptool's number: major × 100 + minor)
const CHIPS = {
  esp32: { name: 'ESP32' },
  esp32s3: { name: 'ESP32-S3' },
  esp32p4: { name: 'ESP32-P4', minRevision: 300 },
};

// the boards tested on hardware: their own guides and pictures
const TESTED = {
  'core2-v13': {
    docs: DOCS + 'core2-v13.md',
    icon: '<svg viewBox="0 0 64 64" fill="none" aria-hidden="true"><rect x="7" y="9" width="50" height="46" rx="7" fill="currentColor" opacity=".12"/><rect x="7" y="9" width="50" height="46" rx="7" stroke="currentColor" stroke-width="2.5"/><rect x="13" y="15" width="38" height="27" rx="2.5" stroke="currentColor" stroke-width="2.5"/><circle cx="20" cy="48.5" r="1.9" fill="currentColor"/><circle cx="32" cy="48.5" r="1.9" fill="currentColor"/><circle cx="44" cy="48.5" r="1.9" fill="currentColor"/></svg>',
  },
  'epaper-1in54-v2': {
    docs: DOCS + 'epaper-1in54-v2.md',
    icon: '<svg viewBox="0 0 64 64" fill="none" aria-hidden="true"><rect x="10" y="8" width="44" height="48" rx="5" fill="currentColor" opacity=".12"/><rect x="10" y="8" width="44" height="48" rx="5" stroke="currentColor" stroke-width="2.5"/><rect x="16" y="14" width="32" height="32" rx="1.5" stroke="currentColor" stroke-width="2.5"/><path d="M22 24h20M22 30h14M22 36h17" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/><path d="M54 20v6M54 34v6" stroke="currentColor" stroke-width="4" stroke-linecap="round"/></svg>',
  },
};

/** Those tested on hardware first, the rest as generated: by kind of screen, then by name. */
export const BOARDS = BOARD_DATA
  .map((b) => ({
    docs: DOCS + 'other-boards.md',
    ...b,
    ...TESTED[b.id],
    chip: CHIPS[b.soc].name,
    minRevision: CHIPS[b.soc].minRevision || 0,
    flashBytes: b.flashMb * MB,
  }))
  .sort((a, b) => b.hardware - a.hardware);

export function boardById(id) {
  return BOARDS.find((b) => b.id === id) || null;
}

// ---- what a connected chip says about its board

/**
 * Why `board` cannot be the one behind `device` ({chipName, flashBytes, revision}), or null: the
 * chip, its flash size and, on the ESP32-P4, its revision. Null is no proof: many boards share them.
 */
export function mismatch(board, device) {
  if (board.chip !== device.chipName) return 'chip';
  if (board.minRevision && !(device.revision >= board.minRevision)) return 'revision';
  if (board.flashBytes !== device.flashBytes) return 'flash';
  return null;
}

/** The boards that can be behind this chip. */
export function boardsLike(device, boards = BOARDS) {
  return boards.filter((b) => !mismatch(b, device));
}

/** The one to propose for this chip: the board tested on hardware, if one fits. */
export function recognise(device) {
  return boardsLike(device).find((b) => b.hardware) || null;
}

/** The boards whose name, maker, id, chip or screen contain every word of `query`. */
export function searchBoards(boards, query) {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  return boards.filter((b) => {
    const text = [b.name, b.vendor, b.id, b.chip, b.kind, b.screen.replace('×', 'x')].join(' ').toLowerCase();
    return words.every((w) => text.includes(w.replace('×', 'x')));
  });
}

// ---- USB

// the ports of these boards: the chip's own, or a USB-UART bridge
const USB = [
  { vid: 0x303a, pid: 0x1001, name: 'USB Serial/JTAG' },
  { vid: 0x303a, name: 'Espressif USB' },
  { vid: 0x1a86, pid: 0x55d4, name: 'CH9102' },
  { vid: 0x1a86, name: 'WCH' },
  { vid: 0x10c4, pid: 0xea60, name: 'CP210x' },
  { vid: 0x10c4, name: 'Silicon Labs' },
  { vid: 0x0403, name: 'FTDI' },
];

/** What a port is (`SerialPort.getInfo()`), in a word or two. */
export function usbName(info) {
  const u = USB.find((x) => info && x.vid === info.usbVendorId && (x.pid === undefined || x.pid === info.usbProductId));
  return u ? u.name : 'USB';
}

/** The chip's own USB Serial/JTAG port (no bridge): Espressif's VID with PID 0x1001. */
export function isUsbJtag(info) {
  return !!info && info.usbVendorId === 0x303a && info.usbProductId === 0x1001;
}

/** Web Serial `requestPort` filters: the makers of those ports. */
export function usbFilters() {
  return [...new Set(USB.map((u) => u.vid))].map((usbVendorId) => ({ usbVendorId }));
}

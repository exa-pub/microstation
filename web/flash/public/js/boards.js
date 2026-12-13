// The boards MicroStation runs on. `id` is the firmware's board id (BoardCaps.id) and the
// prefix of its release images; `chip` is what esptool-js reports as CHIP_NAME.
const DOCS = 'https://github.com/exa-pub/microstation/blob/main/docs/install/';

export const BOARDS = [
  {
    id: 'core2-v13',
    name: 'M5Stack Core2 v1.3',
    short: 'Core2',
    chip: 'ESP32',
    flashBytes: 16 * 1024 * 1024,
    settingsAt: 0x820000, // the kv partition (firmware/partitions.csv): beyond any image
    // the USB-UART bridge: CH9102F on v1.3, CP2104 on earlier batches
    usb: [
      { vid: 0x1a86, pid: 0x55d4, what: 'CH9102 USB-UART bridge' },
      { vid: 0x10c4, pid: 0xea60, what: 'CP2104 USB-UART bridge' },
    ],
    docs: DOCS + 'core2-v13.md',
    icon: '<svg viewBox="0 0 64 64" fill="none" aria-hidden="true"><rect x="7" y="9" width="50" height="46" rx="7" fill="currentColor" opacity=".12"/><rect x="7" y="9" width="50" height="46" rx="7" stroke="currentColor" stroke-width="2.5"/><rect x="13" y="15" width="38" height="27" rx="2.5" stroke="currentColor" stroke-width="2.5"/><circle cx="20" cy="48.5" r="1.9" fill="currentColor"/><circle cx="32" cy="48.5" r="1.9" fill="currentColor"/><circle cx="44" cy="48.5" r="1.9" fill="currentColor"/></svg>',
  },
  {
    id: 'epaper-1in54-v2',
    name: 'Waveshare ESP32-S3-ePaper-1.54 V2',
    short: 'e-paper',
    chip: 'ESP32-S3',
    flashBytes: 8 * 1024 * 1024,
    settingsAt: 0x760000, // the kv partition (firmware/partitions-8mb.csv): beyond any image
    // the chip's own USB Serial/JTAG port
    usb: [{ vid: 0x303a, pid: 0x1001, what: 'ESP32-S3 USB Serial/JTAG' }],
    docs: DOCS + 'epaper-1in54-v2.md',
    icon: '<svg viewBox="0 0 64 64" fill="none" aria-hidden="true"><rect x="10" y="8" width="44" height="48" rx="5" fill="currentColor" opacity=".12"/><rect x="10" y="8" width="44" height="48" rx="5" stroke="currentColor" stroke-width="2.5"/><rect x="16" y="14" width="32" height="32" rx="1.5" stroke="currentColor" stroke-width="2.5"/><path d="M22 24h20M22 30h14M22 36h17" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/><path d="M54 20v6M54 34v6" stroke="currentColor" stroke-width="4" stroke-linecap="round"/></svg>',
  },
];

export function boardById(id) {
  return BOARDS.find((b) => b.id === id) || null;
}

/** The board a USB port most likely belongs to (`SerialPort.getInfo()`), before it is opened. */
export function boardFromUsb(info) {
  if (!info || info.usbVendorId == null) return null;
  return BOARDS.find((b) => b.usb.some((u) => u.vid === info.usbVendorId && u.pid === info.usbProductId)) || null;
}

/** The board with this chip (esptool-js CHIP_NAME), or null. */
export function boardFromChip(chipName) {
  return BOARDS.find((b) => b.chip === chipName) || null;
}

/** The chip's own USB Serial/JTAG port (no bridge): Espressif's VID with PID 0x1001. */
export function isUsbJtag(info) {
  return !!info && info.usbVendorId === 0x303a && info.usbProductId === 0x1001;
}

/** Web Serial `requestPort` filters: every known USB id. */
export function usbFilters() {
  return BOARDS.flatMap((b) => b.usb.map((u) => ({ usbVendorId: u.vid, usbProductId: u.pid })));
}

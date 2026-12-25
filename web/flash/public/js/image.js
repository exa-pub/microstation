// What is on the flash: the partition table, the otadata slot choice and an application's
// descriptor, read from a few hundred bytes. Also the checks of a downloaded image.

export const PARTITION_TABLE = 0x8000;
// (the same in every partition table of MicroStation: firmware/partitions*.csv)
const BOARD_AT = 0x12000; // the board's id, by which a shared image finds its board
export const APP_AT = 0x20000; // ota_0
const PACKAGE_HEADER = 128; // an update package's; then its trailer, then the application
const BOOT_BYTES = 0x9000; // the bootloader and the partition table
const APP_DESC_MAGIC = 0xabcd5432;
const IMAGE_MAGIC = 0xe9;

const u32 = (b, o) => (b[o] | (b[o + 1] << 8) | (b[o + 2] << 16) | (b[o + 3] << 24)) >>> 0;
const cstr = (b, o, n) => {
  let end = o;
  while (end < o + n && b[end] !== 0) end++;
  return new TextDecoder().decode(b.subarray(o, end));
};

/** The partition table at 0x8000 → [{label, type, subtype, offset, size}] (empty if none). */
export function parsePartitions(bytes) {
  const out = [];
  for (let i = 0; i + 32 <= bytes.length; i += 32) {
    if (bytes[i] !== 0xaa || bytes[i + 1] !== 0x50) break;
    out.push({
      type: bytes[i + 2], subtype: bytes[i + 3],
      offset: u32(bytes, i + 4), size: u32(bytes, i + 8),
      label: cstr(bytes, i + 12, 16),
    });
  }
  return out;
}

/** Where the settings start (the `kv` partition), or null without one. */
export function settingsAt(parts) {
  const kv = parts.find((p) => p.label === 'kv');
  return kv ? kv.offset : null;
}

/** CRC-32 as the ROM's `esp_rom_crc32_le(init, data)`. */
export function crc32le(init, data) {
  let crc = ~init >>> 0;
  for (const byte of data) {
    crc ^= byte;
    for (let k = 0; k < 8; k++) crc = crc & 1 ? (crc >>> 1) ^ 0xedb88320 : crc >>> 1;
  }
  return ~crc >>> 0;
}

/**
 * The slot the second-stage bootloader starts (0 or 1) from the two otadata entries, as it
 * chooses: the usable entry with the higher sequence number; slot 0 if none is usable.
 */
export function activeSlot(entry0, entry1) {
  let best = null;
  for (const e of [entry0, entry1]) {
    if (!e || e.length < 32) continue;
    const seq = u32(e, 0), state = u32(e, 24), crc = u32(e, 28);
    const seqBytes = e.subarray(0, 4);
    const usable = seq !== 0xffffffff && state !== 3 && state !== 4 && crc === crc32le(0xffffffff, seqBytes);
    if (usable && (best === null || seq > best)) best = seq;
  }
  return best === null ? 0 : (best - 1) % 2;
}

/** An application image's descriptor (its first 0x120 bytes) → {project, version, date} or null. */
export function parseAppDesc(bytes) {
  if (!bytes || bytes.length < 0x20 + 128 || bytes[0] !== IMAGE_MAGIC) return null;
  const d = 0x20;
  if (u32(bytes, d) !== APP_DESC_MAGIC) return null;
  return {
    version: cstr(bytes, d + 16, 32),
    project: cstr(bytes, d + 48, 32),
    date: cstr(bytes, d + 96, 16),
  };
}

/**
 * The application partitions the bootloader chooses from: {slots: [partition], otadata} with
 * otadata null when the table has no A/B slots (a factory app). Null when there is no table.
 */
export function bootLayout(parts) {
  const ota0 = parts.find((p) => p.type === 0 && p.subtype === 0x10);
  const ota1 = parts.find((p) => p.type === 0 && p.subtype === 0x11);
  const otadata = parts.find((p) => p.type === 1 && p.subtype === 0);
  const factory = parts.find((p) => p.type === 0 && p.subtype === 0);
  if (factory) return { slots: [factory], otadata: null };
  if (ota0 && ota1 && otadata) return { slots: [ota0, ota1], otadata: otadata.offset };
  if (ota0) return { slots: [ota0], otadata: null };
  return null;
}

/** The board's id as the firmware reads it (crates/fwupdate/src/board.rs). */
export function boardRecord(id) {
  const out = new Uint8Array(28);
  out.set(new TextEncoder().encode('MSBOARD1' + id));
  new DataView(out.buffer).setUint32(24, crc32le(0, out.subarray(0, 24)), true);
  return out;
}

/**
 * The start of a board's flash from a release's shared image: bootloader, partition table, the
 * board's id, application. All between them is erased (0xFF): what an earlier firmware left where
 * the id is, and the choice of the slot. Null if the files are not what they should be.
 */
export function mergedImage(boot, pkg, boardId) {
  if (boot.length !== BOOT_BYTES || new TextDecoder().decode(pkg.subarray(0, 4)) !== 'GBFW') return null;
  // (crates/fwupdate/src/package.rs: the trailer's length, the application's)
  const at = PACKAGE_HEADER + u32(pkg, 12);
  const app = pkg.subarray(at, at + u32(pkg, 40));
  if (app[0] !== IMAGE_MAGIC || app.length !== u32(pkg, 40)) return null;
  const out = new Uint8Array(APP_AT + app.length).fill(0xff);
  out.set(boot);
  out.set(boardRecord(boardId), BOARD_AT);
  out.set(app, APP_AT);
  return out;
}

/**
 * Checks a merged image against the chip before it is written: the bootloader's header sits at
 * the chip's bootloader offset and names the chip. Returns an error text or null.
 */
export function checkMergedImage(image, chip) {
  const at = chip.BOOTLOADER_FLASH_OFFSET;
  if (image.length < at + 24 || image[at] !== IMAGE_MAGIC) return 'The image has no bootloader where this chip expects one.';
  const chipId = image[at + 12] | (image[at + 13] << 8);
  if (chip.IMAGE_CHIP_ID != null && chipId !== chip.IMAGE_CHIP_ID) return `The image is for another chip than the ${chip.CHIP_NAME}.`;
  return null;
}

/** `aa:bb:cc:dd:ee:ff` → `••:••:••:••:EE:FF` (only the last two bytes are shown). */
export function maskMac(mac) {
  const parts = String(mac).split(':');
  if (parts.length !== 6) return '';
  return parts.map((p, i) => (i < 4 ? '••' : p.toUpperCase())).join(':');
}

/** Masks every MAC address in a line of log text. */
export function maskMacs(text) {
  return String(text).replace(/\b(?:[0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}\b/g, (m) => maskMac(m));
}

export async function sha256Hex(bytes) {
  const d = new Uint8Array(await crypto.subtle.digest('SHA-256', bytes));
  return Array.from(d, (x) => x.toString(16).padStart(2, '0')).join('');
}

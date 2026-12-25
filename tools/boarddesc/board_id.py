#!/usr/bin/env python3
"""The board's id on the flash, by which a shared image finds its board
(crates/fwupdate/src/board.rs, docs/decisions/shared-images.md).

    python3 tools/boarddesc/board_id.py ID IMAGE    # into a merged image, in place
    python3 tools/boarddesc/board_id.py ID -o FILE  # alone, to write at 0x12000
"""
import re, sys, zlib

BOARD_AT = 0x12000


def record(id):
    if not re.fullmatch(r"[a-z0-9_-]{1,16}", id):
        raise ValueError(f"no board id: {id!r}")
    r = b"MSBOARD1" + id.encode().ljust(16, b"\0")
    return r + zlib.crc32(r).to_bytes(4, "little")


def write(image, id):
    """The id into the merged image (a bytearray)."""
    r = record(id)
    if any(b != 0xFF for b in image[BOARD_AT:BOARD_AT + 0x1000]):
        raise ValueError(f"the image has something at {BOARD_AT:#x}")
    image[BOARD_AT:BOARD_AT + len(r)] = r


def main():
    if len(sys.argv) == 4 and sys.argv[2] == "-o":
        with open(sys.argv[3], "wb") as f:
            f.write(record(sys.argv[1]))
    elif len(sys.argv) == 3:
        with open(sys.argv[2], "r+b") as f:
            image = bytearray(f.read())
            write(image, sys.argv[1])
            f.seek(0)
            f.write(image)
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()

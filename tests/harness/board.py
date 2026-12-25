"""The board the end-to-end suites run: $STATION_BOARD (an id under boards/, default the Core2
v1.3), on the image it shares with its chip's other boards of the same UI. What the suites need of it comes from its descriptor: m5emu's device, the console, the
flash's size and partitions (the table firmware/build.sh picks), the co-processor's firmware.
$STATION_DEVICE and $STATION_CONSOLE still name another device or console."""
import csv, json, os, tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
ID = os.environ.get("STATION_BOARD", "core2-v13")

with open(os.path.join(ROOT, "boards", ID, "board.toml"), "rb") as f:
    DESC = tomllib.load(f)

SOC = DESC["chip"]["soc"]
FLASH_SIZE = DESC["chip"]["flash_mb"] << 20
DEVICE = os.environ.get("STATION_DEVICE") or DESC["board"]["m5emu"]
CONSOLE = os.environ.get("STATION_CONSOLE") or ("usb" if DESC["station"].get("console") == "usb-serial-jtag" else "uart0")
TOUCH = "touch" in DESC["station"].get("input", {})
PIXELS = DESC["station"]["screen"]["pixels"]
ROUND = DESC["station"]["screen"].get("corner_radius", 0) * 2 >= min(PIXELS)
DUPLEX = DESC["station"].get("audio", {}).get("duplex") == "full"


def _image():
    """The image the board is on (the installer's list, written by tools/boarddesc)."""
    with open(os.path.join(ROOT, "web/flash/public/js/board-data.js")) as f:
        return next(b["image"] for b in (json.loads(l.rstrip(",\n")) for l in f if l.startswith("  {")) if b["id"] == ID)


IMAGE = _image()


def _table():
    """The image's partition table for the board's flash (tools/boarddesc/src/image.rs)."""
    mb = DESC["chip"]["flash_mb"]
    if SOC == "esp32p4":
        return "partitions-p4.csv"
    if mb >= 16:
        return "partitions.csv"
    return "partitions-8mb.csv" if IMAGE == "s3-epaper" else "partitions-8mb-v2.csv"


def _partitions(path):
    """name -> (offset, size) of a partition table in ESP-IDF's CSV form."""
    out = {}
    with open(path) as f:
        rows = [r for r in csv.reader(l for l in f if l.strip() and not l.lstrip().startswith("#"))]
    for r in rows:
        name, _, _, offset, size = (c.strip() for c in r[:5])
        out[name] = (int(offset, 0), int(size, 0))
    return out


PARTITIONS = _partitions(os.path.join(ROOT, "firmware", _table()))
KV_OFF, KV_LEN = PARTITIONS["kv"]            # the settings: saved networks, the account
APP_OFF, APP_SLOT = PARTITIONS["ota_0"]      # the first application slot

# a co-processor (the ESP32-P4's C6): its firmware as tests/boards.py finds it
_cp = DESC.get("wiring", {}).get("coprocessor")
COPROCESSOR = _cp and os.environ.get("COPROCESSOR_IMAGE", os.path.join(ROOT, ".target", "coprocessor", f"{_cp['soc']}.bin"))
EMU_ARGS = ["--coprocessor", COPROCESSOR] if COPROCESSOR else []

# the image tests/run.sh builds for the cloud suites
CLOUD_IMAGE = os.environ.get("STATION_CLOUD_IMAGE") or os.path.join(
    ROOT, "firmware", "target",
    "firmware-cloud.bin" if ID == "core2-v13" else f"{ID}-cloud.bin")

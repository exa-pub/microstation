#!/usr/bin/env python3
"""A board's wiring and m5emu's: draft a descriptor from m5emu's, or compare the two.

    python3 tools/boarddesc/m5emu.py import DEVICE [BOARD-ID]   # print a draft board.toml
    python3 tools/boarddesc/m5emu.py verify BOARD-ID...         # compare with m5emu, exit 1 on a difference

`import` writes the wiring half from `m5emu --wiring DEVICE` (the keys the firmware reads,
docs/decisions/board-descriptor.md) and the station half as a template to fill. `verify`
compares `boards/<id>/board.toml`'s `[chip]`, `[board] touch` and `[wiring]` with the device's,
for a device m5emu builds from data. Lines are compared by what they come to, so a line the
board names (to switch it in `[station.power] up`) equals one written in place. A conflict is a
difference; what only one side says is a note. m5emu: $M5EMU, else
.target/m5emu/target/release/m5emu of this checkout or the main one.
"""
import json, os, subprocess, sys, tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

# the wiring's keys the descriptor carries (m5emu's names), in the order they are written
BUS_KEYS = ["id", "kind", "sda", "scl", "sclk", "mosi", "miso", "mclk", "bclk", "ws", "dout", "din", "tx", "rx",
            "clk", "cmd", "wr", "pclk", "de", "hsync", "vsync", "data", "lines"]
PART_KEYS = ["id", "chip", "part", "variant", "hook", "bus", "address", "addresses", "cs", "dc", "busy", "int",
             "reset", "supply", "enable", "backlight", "bus_power", "i2s", "din", "dout", "after", "echo_of", "echo_inputs",
             "channel", "size", "mount"]
KEY_KEYS = ["id", "pin", "active", "touch_key", "hook", "encoder", "expander", "input", "ladder", "volts", "keypad", "cell"]
LADDER_KEYS = ["pin", "idle_v"]
STRIP_KEYS = ["id", "pin", "leds"]
LINE_KEYS = ["from", "active", "pull", "all"]
PART_LINES = ["reset", "supply", "enable", "backlight", "bus_power"]
CHIP_KEYS = ["soc", "package", "module", "flash_mb", "psram_mb", "psram"]


def _main_checkout():
    try:
        common = subprocess.run(["git", "rev-parse", "--path-format=absolute", "--git-common-dir"], cwd=ROOT,
                                capture_output=True, text=True, check=True).stdout.strip()
        return os.path.dirname(common)
    except (OSError, subprocess.CalledProcessError):
        return ROOT


def m5emu_path():
    return os.environ.get("M5EMU") or next(
        (p for p in (os.path.join(r, ".target", "m5emu", "target", "release", "m5emu") for r in (ROOT, _main_checkout()))
         if os.path.exists(p)), "m5emu")


def device(dev):
    """m5emu's description of a device: id, title, chip, touch, wiring (None: built in Rust)."""
    p = subprocess.run([m5emu_path(), "--wiring", dev], capture_output=True, text=True)
    if p.returncode != 0:
        raise SystemExit(f"m5emu --wiring {dev}: {(p.stderr or p.stdout).strip()}")
    return json.loads(p.stdout)


def board(id):
    with open(os.path.join(ROOT, "boards", id, "board.toml"), "rb") as f:
        return tomllib.load(f)


# ------------------------------------------------------------------------------------------
# The descriptor's wiring half, from m5emu's

def subset(w):
    """m5emu's wiring cut to the keys the descriptor carries."""
    def line(l):
        if isinstance(l, dict):
            out = {k: l[k] for k in LINE_KEYS if k in l}
            if "all" in out:
                out["all"] = [line(x) for x in out["all"]]
            return out["from"] if list(out) == ["from"] else out
        return l
    parts = []
    for p in w.get("part", []):
        q = {k: p[k] for k in PART_KEYS if k in p}
        if "mount" in q:
            q["mount"] = {k: v for k, v in q["mount"].items() if v}
        for k in PART_LINES + ["cs"]:
            if k in q:
                q[k] = line(q[k])
        parts.append(q)
    # (m5emu's voltages are f32s widened: to the millivolt)
    volts = lambda d, keys: {k: round(d[k], 3) if isinstance(d[k], float) else d[k] for k in keys if k in d}
    def bus(b):
        out = {k: b[k] for k in BUS_KEYS if k in b}
        if "lines" in out:
            out["lines"] = {n: line(l) for n, l in out["lines"].items()}
        return out
    out = {"bus": [bus(b) for b in w.get("bus", [])], "part": parts,
           "lines": {n: line(l) for n, l in w.get("lines", {}).items()},
           "key": [volts(x, KEY_KEYS) for x in w.get("key", [])],
           "ladder": [volts(x, LADDER_KEYS) for x in w.get("ladder", [])],
           "strip": [{k: x[k] for k in STRIP_KEYS if k in x} for x in w.get("strip", [])],
           "input": [{"to": i["to"], "from": line(i["from"])} for i in w.get("input", [])]}
    if w.get("battery"):
        out["battery"] = {"pin": w["battery"]["pin"], "ratio": w["battery"]["ratio"]}
    if w.get("expander_line"):
        out["expander_line"] = [{"line": e["line"], "from": e["from"]} for e in w["expander_line"]]
    if w.get("coprocessor"):
        out["coprocessor"] = {k: w["coprocessor"][k] for k in ("soc", "enable", "sdio_slot", "flash_mb")
                              if k in w["coprocessor"]}
    return out


def value(v, key=""):
    """A TOML value, inline."""
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, int):
        return f"{v:#04x}" if key in ("address", "addresses") else str(v)
    if isinstance(v, float):
        return repr(v)
    if isinstance(v, str):
        return json.dumps(v)
    if isinstance(v, list):
        return "[" + ", ".join(value(x, key) for x in v) + "]"
    if isinstance(v, dict):
        return "{ " + ", ".join(f"{k} = {value(x, k)}" for k, x in v.items()) + " }"
    raise TypeError(v)


def wiring_toml(w, notes=None):
    """The `[wiring]` tables: buses, keys, inputs and the battery inline, lines, then the parts.
    `notes` holds comments by place (`bus.<id>`, `key.<id>`, `line.<name>`, `part.<id>`,
    `part.<id>.<key>`): a list of lines before it, or a string after it."""
    notes = notes or {}

    def before(place, indent=""):
        n = notes.get(place)
        return "".join(f"{indent}# {x}\n" for x in n) if isinstance(n, list) else ""

    def after(place):
        n = notes.get(place)
        return f"  # {n}" if isinstance(n, str) else ""

    o = ["[wiring]\n"]
    for table, key in (("bus", "id"), ("key", "id"), ("ladder", "pin"), ("input", "to"), ("strip", "id"), ("expander_line", "line")):
        if w.get(table):
            o.append(f"{table} = [\n")
            for x in w[table]:
                place = f"{table}.{x[key]}"
                o.append(before(place, "  ") + f"  {value(x)},{after(place)}\n")
            o.append("]\n")
    if w.get("battery"):
        o.append(f"battery = {value(w['battery'])}{after('battery')}\n")
    if w.get("coprocessor"):
        o.append(f"coprocessor = {value(w['coprocessor'])}\n")
    if w.get("lines"):
        o.append("\n[wiring.lines]\n")
        for n, l in w["lines"].items():
            o.append(before(f"line.{n}") + f"{n} = {value(l)}{after(f'line.{n}')}\n")
    for p in w.get("part", []):
        place = f"part.{p['id']}"
        o.append("\n" + before(place) + f"[[wiring.part]]{after(place)}\n")
        for k, v in p.items():
            o.append(before(f"{place}.{k}") + f"{k} = {value(v, k)}{after(f'{place}.{k}')}\n")
    return "".join(o)


STATION_TEMPLATE = """
# ============================================================================================
# MicroStation: its choices for this board (docs/decisions/board-descriptor.md)

[station]
id = "{id}"
name = "{title}"
mic_rates = [16000]
speaker_rates = [16000, 24000]
console = "usb-serial-jtag"                 # or "uart"

# [station.bus]
# i2c = {{ khz = 400 }}
# spi = {{ port = 2, mhz = 40 }}

# [station.power]
# pmic = "pmic"
# keep_on = ["dcdc1"]
# battery = "pmic"
# up = []

# [station.screen]
# part = "lcd"
# pixels = [320, 240]
# color = "rgb565"
# refresh = "fast"

# [station.input]
# touch = "touch"
# keys = ["boot"]                           # A, B, C (default: every key on a SoC pin)

# [station.audio]
# codec = "codec"
# mic = "adc"
# speaker = "amp"
# duplex = "full"
# echo_ref = "board-loopback"
"""


def import_(dev, id=None):
    d = device(dev)
    if d.get("wiring") is None:
        raise SystemExit(f"m5emu builds {dev} in Rust: no wiring to import")
    id = id or dev
    chip = {k: d["chip"][k] for k in CHIP_KEYS if k in d["chip"]}
    head = [f"# {d['title']}. Format: docs/decisions/board-descriptor.md.",
            f"# Sources: m5emu's `{dev}` (`m5emu --wiring {dev}`). Emulator-verified only.", "",
            "[board]", 'vendor = ""', f"title = {json.dumps(d['title'])}", 'url = ""', f"m5emu = {json.dumps(dev)}"]
    if d.get("touch"):
        head.append(f"touch = {value(d['touch'])}")
    head += ["", "# " + "=" * 92, "# Wiring: m5emu's `chip` and `wiring` (tools/boarddesc/m5emu.py import)", "",
             "[chip]"] + [f"{k} = {value(v)}" for k, v in chip.items()] + [""]
    return "\n".join(head) + "\n" + wiring_toml(subset(d["wiring"])) + STATION_TEMPLATE.format(id=id, title=d["title"])


# ------------------------------------------------------------------------------------------
# Comparing

FALSE = frozenset({("low", "")})


class Lines:
    """What lines come to, in one wiring: a set of (source, level) that must all hold."""

    def __init__(self, w):
        self.lines = w.get("lines", {})
        self.parts = {p["id"] for p in w.get("part", [])}

    def norm(self, l, depth=0):
        if l is None:
            return frozenset()
        if depth > 8:
            return frozenset({("loop", "")})
        if isinstance(l, int):
            return frozenset({(f"gpio{l}", "high")})
        if isinstance(l, str):
            if l in self.lines:
                return self.norm(self.lines[l], depth + 1)
            if l == "high":
                return frozenset()
            if l == "low":
                return FALSE
            part, _, out = l.partition(".")
            if out == "on" and part in self.parts:
                return frozenset()          # (the SoC runs while its power chip is on)
            return frozenset({(l, "high")})
        if "all" in l:
            terms = frozenset().union(*(self.norm(x, depth + 1) for x in l["all"]))
            inner = FALSE if FALSE <= terms else terms
        else:
            inner = self.norm(l.get("from"), depth + 1)
        if l.get("active") == "low":
            if len(inner) == 1 and inner != FALSE:
                (src, lvl), = inner
                return frozenset({(src, "low" if lvl == "high" else "high")})
            return frozenset({("not", str(sorted(inner)))})
        return inner


def show(n):
    if n == frozenset():
        return "always"
    if n == FALSE:
        return "never"
    return " and ".join(f"{s} {lvl}" for s, lvl in sorted(n))


def compare(ours, dev):
    """(differences, notes) of a descriptor against m5emu's device."""
    diffs, notes = [], []
    theirs_w = subset(dev["wiring"])
    our_w = subset(ours.get("wiring", {}))
    ol, tl = Lines(our_w), Lines(theirs_w)

    def cmp(place, a, b):
        if a is None and b is None:
            return
        if a is None:
            notes.append(f"{place}: only m5emu has it ({value(b)})")
        elif b is None:
            notes.append(f"{place}: only ours has it ({value(a)})")
        elif a != b:
            diffs.append(f"{place}: ours {value(a)}, m5emu {value(b)}")

    def cmp_line(place, a, b):
        if a is None and b is None:
            return
        na, nb = ol.norm(a), tl.norm(b)
        if a is None or b is None:
            if na != nb:
                notes.append(f"{place}: only {'m5emu' if a is None else 'ours'} has it ({show(nb if a is None else na)})")
        elif na != nb:
            diffs.append(f"{place}: ours {show(na)}, m5emu {show(nb)}")

    for k in CHIP_KEYS:
        # (m5emu leaves out a module and a PSRAM mode its package or module names tell)
        if k in ("module", "psram") and k not in dev["chip"]:
            continue
        cmp(f"chip.{k}", ours["chip"].get(k), dev["chip"].get(k))
    cmp("board.touch", ours["board"].get("touch"), dev.get("touch") if ours["board"].get("touch") else None)

    def by(table, key, a, b):
        am, bm = {x[key]: x for x in a.get(table, [])}, {x[key]: x for x in b.get(table, [])}
        for k in list(am) + [k for k in bm if k not in am]:
            if k not in bm:
                notes.append(f"{table}.{k}: only ours has it")
            elif k not in am:
                notes.append(f"{table}.{k}: only m5emu has it")
            else:
                yield k, am[k], bm[k]

    for id, a, b in by("bus", "id", our_w, theirs_w):
        for k in BUS_KEYS[1:]:
            cmp(f"bus.{id}.{k}", a.get(k), b.get(k))
    for id, a, b in by("part", "id", our_w, theirs_w):
        for k in PART_KEYS[1:]:
            if k in ("reset", "backlight", "bus_power"):
                cmp_line(f"part.{id}.{k}", a.get(k), b.get(k))
            elif k not in ("supply", "enable"):
                cmp(f"part.{id}.{k}", a.get(k), b.get(k))
        # (a part is on while its supply and its enable are)
        on = lambda p: {"all": [p[k] for k in ("supply", "enable") if k in p]} if ("supply" in p or "enable" in p) else None
        cmp_line(f"part.{id}.supply+enable", on(a), on(b))
    for id, a, b in by("key", "id", our_w, theirs_w):
        for k in KEY_KEYS[1:]:
            cmp(f"key.{id}.{k}", a.get(k), b.get(k))
    for id, a, b in by("strip", "id", our_w, theirs_w):
        for k in STRIP_KEYS[1:]:
            cmp(f"strip.{id}.{k}", a.get(k), b.get(k))
    for pin, a, b in by("ladder", "pin", our_w, theirs_w):
        cmp(f"ladder.{pin}.idle_v", a.get("idle_v"), b.get("idle_v"))
    for to, a, b in by("input", "to", our_w, theirs_w):
        cmp_line(f"input.{to}", a["from"], b["from"])
    for n, a, b in by("expander_line", "line", our_w, theirs_w):
        cmp(f"expander_line.{n}", a["from"], b["from"])
    cmp("battery", our_w.get("battery"), theirs_w.get("battery"))
    cmp("coprocessor", our_w.get("coprocessor"), theirs_w.get("coprocessor"))
    # a line only one side names is a note unless the other side has it in place or in a
    # line of its own (`amp_enable` = the GPIO46 term of m5emu's `speaker`)
    def meanings(w, lines):
        out = [lines.norm(l) for l in w.get("lines", {}).values()]
        for p in w.get("part", []):
            out += [lines.norm(p[k]) for k in PART_LINES if k in p]
            out.append(lines.norm({"all": [p[k] for k in ("supply", "enable") if k in p]}))
        return out

    ours_m, theirs_m = meanings(our_w, ol), meanings(theirs_w, tl)
    for n in sorted(set(our_w.get("lines", {})) | set(theirs_w["lines"])):
        a, b = our_w.get("lines", {}).get(n), theirs_w["lines"].get(n)
        if a is not None and b is not None:
            cmp_line(f"line.{n}", a, b)
            continue
        side, norm, other = ("ours", ol.norm(a), theirs_m) if a is not None else ("m5emu", tl.norm(b), ours_m)
        if norm and norm != FALSE and any(norm <= m for m in other):
            continue
        notes.append(f"line.{n}: only {side} has it ({show(norm)})")
    return diffs, notes


def verify(id):
    """-> (differences, notes, a summary line)."""
    ours = board(id)
    dev = ours["board"].get("m5emu")
    if not dev:
        return [], [], f"{id}: no m5emu device"
    d = device(dev)
    if d.get("wiring") is None:
        return [], [], f"{id}: m5emu builds {dev} in Rust, nothing to compare"
    diffs, notes = compare(ours, d)
    return diffs, notes, f"{id} against m5emu {dev}: {len(diffs)} differences, {len(notes)} notes"


def main():
    args = sys.argv[1:]
    if len(args) >= 2 and args[0] == "import":
        sys.stdout.write(import_(*args[1:3]))
    elif len(args) >= 2 and args[0] == "verify":
        bad = False
        for id in args[1:]:
            diffs, notes, summary = verify(id)
            print(summary)
            for x in diffs:
                print(f"  differs: {x}")
            for x in notes:
                print(f"  note: {x}")
            bad |= bool(diffs)
        sys.exit(1 if bad else 0)
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()

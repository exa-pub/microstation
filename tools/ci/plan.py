#!/usr/bin/env python3
"""Which firmware images a CI run builds (docs/decisions/ci-boards.md).

    python3 tools/ci/plan.py             # every image (firmware/images.txt), as a JSON list
    python3 tools/ci/plan.py --changed   # those that the checked-out merge commit can change:
                                         # `git diff HEAD^1 HEAD`; none if it changes no input of theirs

A board's directory belongs to its image, a UI profile to its images, a driver to the images with a
board that has its chip; every other input is every image's. The boards and their images are the
installer's list (web/flash/public/js/board-data.js, written by tools/boarddesc).
"""
import json, os, re, subprocess, sys, tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
with open(os.path.join(ROOT, "firmware", "images.txt")) as f:
    IMAGES = f.read().split()
# A driver crate (its directory) and the descriptor chips it drives, where the names differ
# (tools/boarddesc: dcs_table, touch_driver, line_host)
DRIVER_CHIPS = {
    "dcs-spi": ["ili9341", "ili9342c", "st7789", "st7789v2", "st7789p3", "st7796", "st7735s", "gc9107", "gc9309na",
                "nv3023", "nv3030b", "jd9853", "gc9a01", "gc9d01n"],
    "dcs-qspi": ["st77916", "co5300", "sh8601", "spd2010", "axs15231b", "st77922"],
    "rgb-panel": ["st7701s", "gc9503", "st7262"],
    "dsi-panel": ["ek79007", "ili9881c", "jd9365", "st7701s", "st7701", "hx8394", "st7102"],
    "ssd16xx": ["ssd1681", "ssd1677", "ssd1608", "ssd16xx", "ssd2683"],
    "ssd1306": ["ssd1306", "sh1106"],
    "ft6336u": ["ft6336u", "ft6206", "ft6236", "ft5x06", "ft5336", "ft3168", "ft6146"],
    "cst816": ["cst816", "cst816s", "cst816t", "cst816d", "cst820"],
    "gt911": ["gt911", "gt1151"],
    "cst92xx": ["cst9217", "cst9220"],
    "axp2101": ["axp2101", "tg28"],
    "tca9554": ["tca9554", "pca9554", "pca9557"],
    "tca9555": ["tca9555", "tca9535", "xl9555", "xl9535"],
    "ch32v003-io": ["ch32v003", "ch32v006"],
}


def usable():
    """The boards on offer: those that can show the setup's codes ({id, image, flashMb, ...})."""
    with open(os.path.join(ROOT, "web/flash/public/js/board-data.js")) as f:
        return [json.loads(line.rstrip(",\n")) for line in f if line.startswith("  {")]


def descriptor(id):
    with open(os.path.join(ROOT, "boards", id, "board.toml"), "rb") as f:
        return tomllib.load(f)


def firmware_deps():
    """The directories of the path dependencies of the firmware, transitively."""
    seen, stack = set(), ["firmware"]
    while stack:
        d = stack.pop()
        if d in seen:
            continue
        seen.add(d)
        with open(os.path.join(ROOT, d, "Cargo.toml"), "rb") as f:
            t = tomllib.load(f)
        tables = [t.get("dependencies", {}), t.get("build-dependencies", {})]
        tables += [v.get("dependencies", {}) for v in t.get("target", {}).values()]
        tables += list(t.get("patch", {}).values())
        for table in tables:
            for spec in table.values():
                if isinstance(spec, dict) and "path" in spec:
                    stack.append(os.path.normpath(os.path.join(d, spec["path"])))
    return sorted(seen - {"firmware"}, key=len, reverse=True)


def images_of(path, deps):
    """The images that a changed file can change."""
    if path.endswith(".md"):
        return set()
    top, name, *rest = [*path.split("/"), ""]
    if top == "boards":
        # (a board that is not on offer, or gone: any)
        return {b["image"] for b in usable() if b["id"] == name} or set(IMAGES)
    if top in ("firmware", ".github") or path.startswith(("tools/ci/", "tests/boards.py")):
        return set(IMAGES)
    dep = next((d for d in deps if path.startswith(d + "/")), None)
    if dep is None or re.match(r"(tests|benches|examples)/", path[len(dep) + 1:]):
        return set()
    if top == "ui":
        return {i for i in IMAGES if i.endswith("-" + name) or "-" not in i}
    if top == "drivers":
        crate = os.path.basename(dep)
        chips = set(DRIVER_CHIPS.get(crate, [crate]))
        parts = {b["id"]: descriptor(b["id"]).get("wiring", {}).get("part", []) for b in usable()}
        return {b["image"] for b in usable() if chips & {p.get("chip") for p in parts[b["id"]]}} or set(IMAGES)
    return set(IMAGES)


def changed():
    diff = subprocess.run(["git", "diff", "--name-only", "HEAD^1", "HEAD"], cwd=ROOT, capture_output=True, text=True, check=True)
    deps = firmware_deps()
    found = set().union(*(images_of(path, deps) for path in diff.stdout.split()))
    return [i for i in IMAGES if i in found]


def main():
    match sys.argv[1:]:
        case []:
            print(json.dumps(IMAGES))
        case ["--changed"]:
            print(json.dumps(changed()))
        case _:
            sys.exit(__doc__)


if __name__ == "__main__":
    main()

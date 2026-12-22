#!/usr/bin/env python3
"""The CI's board plan, from boards/*/board.toml.

    python3 tools/ci/plan.py release        # the boards tested on hardware (JSON list): their release
                                            # files are in every candidate
    python3 tools/ci/plan.py files          # the build jobs of the other boards' release files (JSON
                                            # matrix), in every stable release and some candidates
    python3 tools/ci/plan.py boards         # every board: id, SoC, images, verified (JSON)
    python3 tools/ci/plan.py shards --scope changed|all [--smoke] [--save] [--summary FILE]
                                            # the link jobs of a run (JSON matrix)

Release files: every usable board, that is, one that can show the setup's codes. The rule is the
board lists' (tools/boarddesc), which write the usable ones to web/flash/public/js/board-data.js.
Tested on hardware: `verified = "hardware"` in `[board]`.
Scope `changed` (pull requests): the representatives below plus the boards the change touches,
from `git diff HEAD^1 HEAD` (the merge commit CI checks out):
- `boards/<id>/`: that board; board features only in firmware/Cargo.toml: those boards;
- a driver crate the firmware links: the boards with a part it drives (DRIVER_CHIPS), or every
  board if none names it (shared helpers);
- `firmware/src/assemble/soc_<soc>.rs`: that SoC's boards;
- any other input of the firmware build (firmware/, the crates it links, the board generator),
  the smoke test, the CI itself: every board;
- anything else (docs, host tools, web pages): the representatives only.
Scope `all`: every board. Each board links its production image (unless it is
tested on hardware: the release job builds those) and its bring-up image; `--smoke` runs
tests/boards.py on each; `--save`: the first shard of each SoC saves the dependency caches.
"""
import json, math, os, re, subprocess, sys, tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
# one of each SoC, audio topology and display class (docs/decisions/ci-boards.md)
REPRESENTATIVES = ["core2-v13", "core2-v11", "epaper-1in54-v2", "esp32-s3-box-3", "touch-lcd-1in83",
                   "magiclick-2p5", "touch-lcd-1in85c", "sensecap-watcher", "bread-s3-lcd", "t-circle-s3-v11",
                   "yunliao-s3", "bread-s3-oled64", "cores3", "lcd-ev-board", "atk-s3-box",
                   "p4-func-ev-v16"]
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
# links per shard: four at a time on a 4-vCPU runner, about 90 s each
LINKS_PER_SHARD = 16
# shards of one run at most (GitHub runs 20 jobs of a public repository at once)
MAX_SHARDS = 18
# boards per job of release files: a job compiles the dependencies once, then links four at a time
FILES_PER_SHARD = 12
USABLE = "web/flash/public/js/board-data.js"


def usable():
    """The ids of the boards with release files."""
    with open(os.path.join(ROOT, USABLE)) as f:
        return [json.loads(line.rstrip(",\n"))["id"] for line in f if line.startswith("  {")]


def load_boards():
    boards = {}
    with_files = set(usable())
    for id in sorted(os.listdir(os.path.join(ROOT, "boards"))):
        path = os.path.join(ROOT, "boards", id, "board.toml")
        if not os.path.exists(path):
            continue
        with open(path, "rb") as f:
            d = tomllib.load(f)
        soc = d["chip"]["soc"]
        boards[id] = {
            "soc": soc,
            "verified": d["board"].get("verified"),
            "usable": id in with_files,
            "chips": {p.get("chip") for p in d.get("wiring", {}).get("part", []) if p.get("chip")},
        }
    for b in boards.values():
        b["release"] = b["verified"] == "hardware"
    if missing := with_files - set(boards):
        sys.exit(f"plan.py: {USABLE} names boards that are not there: {sorted(missing)}")
    return boards


def files(boards):
    """The build jobs of the release files of the boards that ci.yml's release job does not build."""
    matrix = []
    for soc in sorted({b["soc"] for b in boards.values()}):
        ids = [id for id, b in boards.items() if b["soc"] == soc and b["usable"] and not b["release"]]
        n = math.ceil(len(ids) / FILES_PER_SHARD)
        matrix += [{"name": f"{soc} {k + 1}/{n}", "soc": soc, "boards": " ".join(ids[k::n])} for k in range(n)]
    return matrix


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


def git(*args):
    return subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True, check=True).stdout


def board_features(text):
    t = tomllib.loads(text)
    feats = t.get("features", {})
    rest = dict(t, features={k: v for k, v in feats.items() if not k.startswith("board-")})
    return rest, {k[len("board-"):]: v for k, v in feats.items() if k.startswith("board-")}


def touched(boards):
    """-> {board: reason}, from the change of the checked-out merge commit."""
    every = {id: None for id in boards}
    if len(git("rev-list", "--parents", "-n", "1", "HEAD").split()) != 3:
        return {id: "not a merge commit: every board" for id in boards}
    changed = git("diff", "--name-only", "HEAD^1", "HEAD").split()
    deps = firmware_deps()
    out = {}

    def add(ids, reason):
        for id in ids:
            out.setdefault(id, reason)

    def of_soc(soc):
        return [id for id, b in boards.items() if b["soc"] == soc]

    for f in changed:
        parts = f.split("/")
        if f.endswith(".md"):
            continue
        if parts[0] == "boards" and len(parts) > 2:
            add([parts[1]] if parts[1] in boards else [], f"boards/{parts[1]}/")
        elif f == "firmware/Cargo.toml":
            old = git("show", "HEAD^1:firmware/Cargo.toml")
            new = git("show", "HEAD:firmware/Cargo.toml")
            (o_rest, o_b), (n_rest, n_b) = board_features(old), board_features(new)
            if o_rest == n_rest:
                add([id for id in set(o_b) | set(n_b) if o_b.get(id) != n_b.get(id) and id in boards],
                    "its feature in firmware/Cargo.toml")
            else:
                add(every, f)
        elif m := re.fullmatch(r"firmware/src/assemble/soc_(\w+)\.rs", f):
            add(of_soc(m.group(1)), f)
        elif parts[0] == "firmware" or parts[:2] in (["tools", "ci"], [".github", "workflows"]) \
                or f == "tests/boards.py":
            add(every, f)
        else:
            dep = next((d for d in deps if f.startswith(d + "/")), None)
            if dep is None or re.match(r"(tests|benches|examples)/", f[len(dep) + 1:]):
                continue
            if dep.startswith("drivers/"):
                chips = set(DRIVER_CHIPS.get(os.path.basename(dep), [os.path.basename(dep)]))
                users = [id for id, b in boards.items() if b["chips"] & chips]
                add(users or every, f"{dep}/")
            else:
                add(every, f"{dep}/")
    return out


def shards(boards, scope, smoke, save):
    if scope == "all":
        why = {id: "every board" for id in boards}
    elif scope == "changed":
        why = touched(boards)
        for id in REPRESENTATIVES:
            if id in boards:
                why.setdefault(id, "representative")
    else:
        why = {}
    # (link count per board: production unless the release job builds it, and bring-up)
    links = {id: 1 + (not boards[id]["release"]) for id in why}
    per = max(LINKS_PER_SHARD, math.ceil(sum(links.values()) / MAX_SHARDS))
    matrix = []
    for soc in sorted({boards[id]["soc"] for id in why}):
        ids = sorted(id for id in why if boards[id]["soc"] == soc)
        n = math.ceil(sum(links[id] for id in ids) / per)
        for k in range(n):
            mine = ids[k::n]
            matrix.append({
                "name": f"{soc} {k + 1}/{n}",
                "soc": soc,
                "prod": " ".join(id for id in mine if links[id] == 2),
                "bringup": " ".join(mine),
                "smoke": " ".join(mine) if smoke else "",
                "save": save and k == 0,
            })
    summary = [f"### Boards: {len(why)} of {len(boards)} ({scope}), {len(matrix)} shards", "",
               "| Board | SoC | Why |", "| --- | --- | --- |"]
    summary += [f"| {id} | {boards[id]['soc']} | {why[id]} |" for id in sorted(why)]
    return matrix, "\n".join(summary) + "\n"


def main():
    args = sys.argv[1:]
    boards = load_boards()
    if args[:1] == ["release"]:
        print(json.dumps([id for id, b in boards.items() if b["release"]]))
    elif args[:1] == ["files"]:
        print(json.dumps(files(boards)))
    elif args[:1] == ["boards"]:
        print(json.dumps({id: {k: v for k, v in b.items() if k != "chips"} for id, b in boards.items()}, indent=1))
    elif args[:1] == ["shards"] and "--scope" in args:
        scope = args[args.index("--scope") + 1]
        if scope not in ("changed", "all", "none"):
            sys.exit("plan.py: --scope changed, all or none")
        matrix, summary = shards(boards, scope, "--smoke" in args, "--save" in args)
        if "--summary" in args:
            with open(args[args.index("--summary") + 1], "a") as f:
                f.write(summary)
        print(json.dumps(matrix))
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()

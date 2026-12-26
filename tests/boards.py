#!/usr/bin/env python3
"""A smoke test of every board in m5emu, each on the image it shares with others: it boots, its I2C chips answer, the first screen is
drawn and stays (on a round glass inside its circle), the colour test picture shows its bars
where and as they are named (the red/blue order, inversion and mounting fit the glass), taps are
read where they were, a key press or a knob's turn changes the screen, an AMOLED's own brightness
dims and darkens it, the microphone hears a tone, the speaker plays (what its codec, DAC or
amplifier puts out reaches the host), and where the speaker's signal is wired back to the ADC
(board loopback) or the codec returns it (codec-internal), the reference carries what the speaker
plays. A WiFi co-processor (the ESP32-P4's C6) comes up when its firmware is there:
$COPROCESSOR_IMAGE, else .target/coprocessor/<soc>.bin (an ESP-Hosted slave).

    python3 tests/boards.py sticks3 cores3        # build their images, then run each board
    python3 tests/boards.py s3-compact            # an image (firmware/images.txt): all of its boards
    python3 tests/boards.py                       # every image
    python3 tests/boards.py --no-build sticks3    # the images built last time
    python3 tests/boards.py --jobs 4 s3-compact   # boards at once (default 1)

The image is the bring-up build (`--features bringup`: its console records the microphone);
it lands in .target/boards/, built in one target directory per chip (.target/boards/fw-<chip>, or
$CARGO_TARGET_DIR); the boards of an image differ only in the id on the flash and its size. One
emulator run per board: m5emu boots once
and forks a branch per check (`--branches`), headless, `--fast`, without network, with a fixed
seed and clock. The board's wiring is compared with m5emu's first (`tools/boarddesc/m5emu.py
verify`): a difference fails the board. Needs m5emu ($M5EMU, default
`.target/m5emu/target/release/m5emu` of this checkout or the main one; `tools/ci/m5emu.sh DIR`
builds the one CI runs). Evidence: tests/evidence/boards/<id>/ (screenshots, console, the
emulator's report, result.txt).
"""
import concurrent.futures, json, os, re, struct, subprocess, sys, time, tomllib, zlib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "tools", "boarddesc"))
import board_id, m5emu  # noqa: E402

M5EMU = m5emu.m5emu_path()
OUT = os.path.join(ROOT, ".target", "boards")
EVIDENCE = os.path.join(ROOT, "tests", "evidence", "boards")
# emulated seconds: two screenshots of the first screen, then the microphone, the speaker (with
# the reference), a tap; the end
SHOT_A, SHOT_B, MIC_AT, DUPLEX_AT, TAP_AT, END = 7.0, 8.5, 9.0, 11.0, 15.0, 16.0
# the keys' and the knob's branches: a press (or a detent) at KEY_AT, the screen at KEY_SHOT
# (after the next screen's set-up), against a branch without either
KEY_AT, KEY_SHOT = 8.6, 11.0
# The longest the audio may wait for the APP core while the UI draws whole screens one after
# another, ms, of the 128 ms of sound it has queued; less on the P4, whose cache misses m5emu does
# not count. More: a UI step holds the core too long (docs/decisions/ui-frames.md).
AUDIO_WAIT_MS = {"esp32": 80, "esp32s3": 80, "esp32p4": 40}
# Where m5emu's `screen_rotation` is wrong, the turn that shows the maker's own firmware upright:
# RaspiAudio's radio.bin (github.com/RASPIAUDIO/esphomeRadio) needs 270, m5emu says 90.
ROTATION = {"muse-radio": 270}


def board(id):
    with open(os.path.join(ROOT, "boards", id, "board.toml"), "rb") as f:
        return tomllib.load(f)


# an image's chip (its name begins with it, tools/boarddesc/src/image.rs)
CHIPS = {"esp32": "esp32", "s3": "esp32s3", "p4": "esp32p4"}


def build(image):
    os.makedirs(OUT, exist_ok=True)
    env = dict(os.environ, OUT=os.path.join(OUT, f"{image}.bin"))
    env.setdefault("CARGO_TARGET_DIR", os.path.join(OUT, f"fw-{CHIPS[image.split('-')[0]]}"))
    env.setdefault("CARGO_PROFILE_RELEASE_DEBUG", "0")
    t0 = time.time()
    subprocess.run([os.path.join(ROOT, "firmware", "build.sh"), image, "--features", "bringup"],
                   env=env, check=True, stdout=subprocess.DEVNULL)
    print(f"== {image}: built in {time.time() - t0:.0f} s", flush=True)


def images():
    """The images and their boards."""
    with open(os.path.join(ROOT, "firmware", "images.txt")) as f:
        names = f.read().split()
    env = dict(os.environ, CARGO_TARGET_DIR=os.path.join(ROOT, ".target", "boarddesc"))
    def boards_of(image):
        return subprocess.run(["cargo", "run", "-q", "--example", "image", "--", image], check=True, text=True, env=env,
                              cwd=os.path.join(ROOT, "tools", "boarddesc"), stdout=subprocess.PIPE).stdout.split()
    return {image: boards_of(image) for image in names}


def with_id(image, id):
    """The image for a flash of the board's size, with the board's id (without, as in the field,
    for the board whose stations have none)."""
    mb = board(id)["chip"]["flash_mb"]
    with open(os.path.join(OUT, f"{image}-{mb}mb.bin"), "rb") as f:
        data = bytearray(f.read())
    if not board(id)["station"].get("without_id"):
        board_id.write(data, id)
    path = os.path.join(OUT, f"{image}.{id}.bin")
    with open(path, "wb") as f:
        f.write(data)
    return path


def png_pixels(path):
    """-> (w, h, rows of RGB tuples) of an 8-bit RGB PNG (the emulator's screenshots)."""
    data = open(path, "rb").read()
    w, h, depth, ctype = struct.unpack(">IIBB", data[16:26])
    assert depth == 8 and ctype in (2, 6), f"{path}: not 8-bit RGB"
    bpp = 3 if ctype == 2 else 4
    raw, at = b"", 8
    while at < len(data):
        n, kind = struct.unpack(">I4s", data[at:at + 8])
        if kind == b"IDAT":
            raw += data[at + 8:at + 8 + n]
        at += 12 + n
    raw = zlib.decompress(raw)
    rows, prev, stride = [], bytearray(w * bpp), w * bpp
    for y in range(h):
        f, line = raw[y * (stride + 1)], bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for i in range(stride):
            a = line[i - bpp] if i >= bpp else 0
            b, c = prev[i], prev[i - bpp] if i >= bpp else 0
            if f == 1: line[i] = (line[i] + a) & 255
            elif f == 2: line[i] = (line[i] + b) & 255
            elif f == 3: line[i] = (line[i] + (a + b) // 2) & 255
            elif f == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                line[i] = (line[i] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
        rows.append([tuple(line[i:i + 3]) for i in range(0, stride, bpp)])
        prev = line
    return w, h, rows


# the colour test's bars (firmware/src/probe/lcd.rs) in its four columns, from the top
BARS = [["red", "cyan"], ["green", "magenta"], ["blue", "white"], ["yellow", "black"]]
NAMES = {(1, 0, 0): "red", (0, 1, 0): "green", (0, 0, 1): "blue", (1, 1, 0): "yellow",
         (0, 1, 1): "cyan", (1, 0, 1): "magenta", (1, 1, 1): "white", (0, 0, 0): "black"}


def turned_by(rotation, panel, size):
    """How far the station's picture of `size` is turned clockwise from the panel's axes, which are
    those of m5emu's pictures and touches: as the case turns the panel, but not at all where the
    station uses a glass that lies in its case on its end."""
    return rotation if (panel if rotation % 180 == 0 else panel[::-1]) == size else 0


def on_panel(x, y, w, h, degrees):
    """A point of the station's `w` x `h` picture in the axes of the panel, which is turned by
    `degrees` clockwise."""
    for _ in range(degrees // 90):
        x, y, w, h = y, w - 1 - x, h, w
    return x, y


def bars(path, size, rotation):
    """The colours of the bars, of a picture of `size` on a panel the case turns by `rotation`:
    down each column (what most of a row is), from the first colour (the title over them is black
    and white) to the second, thin runs (outlines, text) left out."""
    w, h, px = png_pixels(path)
    for _ in range(turned_by(rotation, [w, h], size) // 90):
        px = [list(r) for r in zip(*px[::-1])]
    return bars_of(px)


def bars_of(px):
    w, h = len(px[0]), len(px)
    top = max(max(p) for row in px for p in row)
    cols = []
    for c in range(4):
        xs, runs = range(w * c // 4 + 2, w * (c + 1) // 4 - 2, max(1, w // 128)), []
        for y in range(h):
            row = [NAMES[tuple(int(v * 2 > top) for v in px[y][x])] for x in xs]
            name = max(sorted(set(row)), key=row.count)
            if runs and runs[-1][0] == name:
                runs[-1][1] += 1
            else:
                runs.append([name, 1])
        seen = [n for n, k in runs if k >= max(3, h // 40)]
        while seen and seen[0] in ("black", "white"):
            seen.pop(0)
        cols.append([n for i, n in enumerate(seen) if i == 0 or n != seen[i - 1]][:2])
    return cols


def run(id, image):
    b = board(id)
    dev, soc = b["board"]["m5emu"], b["chip"]["soc"]
    st = b["station"]
    audio, screen, touch = st.get("audio", {}), st["screen"], st.get("input", {}).get("touch")
    parts = {p["id"]: p for p in b.get("wiring", {}).get("part", [])}
    d = os.path.join(EVIDENCE, id)
    os.makedirs(d, exist_ok=True)
    out, errs = [], []
    # ---- the wiring against m5emu's
    diffs, notes, summary = m5emu.verify(id)
    out.append(f"wiring: {summary.split(': ', 1)[1]}")
    out += [f"  note: {n}" for n in notes]
    errs += [f"wiring: {x}" for x in diffs]
    w, h = screen["pixels"]
    device = m5emu.device(dev)
    rotation = ROTATION.get(id, device["screen_rotation"])
    # the console's lines: m5emu's `serial` is an S3's or a P4's USB port (and the ESP32's UART0)
    ser = "uart0" if soc in ("esp32s3", "esp32p4") and st.get("console") == "uart" else "serial"
    # the first recording starts the codec (whose start is muted for its settling), the second
    # runs on it: 1 kHz at 80 dB SPL for the microphones meanwhile, a phone's tone at arm's length
    # (m5emu's amplitude 1 is 94 dB SPL)
    script = [f"{MIC_AT} {ser} mic 300", f"{MIC_AT + 0.05} {ser} mic 1000", f"{MIC_AT} mic 1000 1.8 0.2"]
    reference = audio.get("echo_ref") in ("board-loopback", "codec-internal")
    if reference:
        script.append(f"{DUPLEX_AT} {ser} duplex 2")
    elif audio.get("speaker"):
        # 1 kHz at 24 kHz, the rate of a call's downlink
        script.append(f"{DUPLEX_AT} {ser} spk 24000 1000 600")
    # taps on the top edge, where no screen has a control, left of the middle, and near the opposite
    # corner: one alone may be read right by a wrong mapping
    taps = [(w // 4, 2), (w - 1 - w // 16, h - 1 - h // 16)]
    if touch:
        rotated = turned_by(rotation, device["touch"], [w, h])
        for i, (x, y) in enumerate(taps):
            x, y = on_panel(x, y, w, h, rotated)
            script += [f"{TAP_AT + i / 2} touch {x} {y} 1", f"{TAP_AT + i / 2 + 0.2} touch {x} {y} 0"]
    with open(os.path.join(d, "script.txt"), "w") as f:
        f.write("\n".join(script) + "\n")
    branches = [
        {"name": "a", "seconds": SHOT_A, "screenshot": "a.png", "stdout": "a.out", "stderr": "a.err"},
        {"name": "b", "seconds": SHOT_B, "screenshot": "b.png", "stdout": "b.out", "stderr": "b.err"},
        {"name": "main", "seconds": END, "script": "script.txt", "screenshot": "end.png",
         "stdout": "console.log", "stderr": "report.txt"},
    ]
    # Select on the first screen where the UI reads keys (no touch, a knob, or a keypad): one key pressed
    # twice, else key B (a knob's push; on e-paper twice, its own model); a knob's detent (next)
    # in a branch of its own
    wkeys = b.get("wiring", {}).get("key", [])
    order = st.get("input", {}).get("keys")
    # (`pmic`: the PMIC's power key, which m5emu does not model)
    keys = [next(k for k in wkeys if k["id"] == i) for i in order if i != "pmic"] if order else [k for k in wkeys if "pin" in k]
    knob = any("encoder" in k for k in wkeys)

    def tap(k, at, ms):
        down = json.dumps({"t": "key", "name": k["id"], "down": True}, separators=(",", ":"))
        return [f"{at} board {down}", f"{at + ms / 1000} board {down.replace('true', 'false')}"]

    steps = []
    # (an e-paper's refresh takes 2.2 s)
    shot = KEY_SHOT + 2 if screen.get("refresh") == "slow" else KEY_SHOT
    # (a keypad's keys are read beside a touch panel)
    keypad = any("keypad" in k for k in keys)
    if knob or not touch or keypad:
        if len(keys) == 1 and not knob:
            steps = tap(keys[0], KEY_AT, 80) + tap(keys[0], KEY_AT + 0.2, 80)
        elif keys:
            b_key = keys[min(1, len(keys) - 1)]
            steps = tap(b_key, KEY_AT, 150)
            if screen.get("refresh") == "slow":
                steps = tap(b_key, KEY_AT, 80) + tap(b_key, KEY_AT + 0.2, 80)
    # (of two encoders the one `[station.input] knob` names: m5emu's `knob` turns the first, so
    # its contacts' quadrature by hand, 2 ms a phase)
    # A compact screen's first card has nothing to turn to: there the detent comes after the
    # key's press, on the next screen, and is compared with the key's branch.
    round_ = screen.get("corner_radius", 0) * 2 >= min(screen.get("pixels", [1, 1]))
    after = knob and not round_ and steps
    at = KEY_AT + 1.0 if after else KEY_AT
    named = next((k["encoder"] for k in wkeys if k["id"] == st.get("input", {}).get("knob")), None)
    detent = [f"{at + 0.002 * i:.3f} gpio {named[p]} {l}" for i, (p, l) in
              enumerate([(0, 0), (1, 0), (0, 1), (1, 1)])] if named else [f"{at} knob cw 1"]
    turn = ((steps if after else []) + detent) if knob else []
    # an AMOLED's brightness (the panel's WRDISBV): the backlight levels the dimming sets
    panel = screen.get("backlight") == "panel"
    levels = [("dim", [f"{KEY_AT} {ser} screen dim"]), ("dark", [f"{KEY_AT} {ser} screen off"])] if panel else []
    # the colour test picture
    colours = screen.get("color") == "rgb565"
    press = None
    mic = bool(audio.get("mic"))
    if steps or turn or levels or colours or mic:
        def branch(name, script):
            with open(os.path.join(d, f"{name}.txt"), "w") as f:
                f.write("\n".join(script) + "\n")
            return {"name": name, "seconds": shot, "script": f"{name}.txt", "screenshot": f"{name}.png",
                    "stdout": f"{name}.out", "stderr": f"{name}.err"}
        # (in the order they fork from the trunk: at their first action, or their end)
        if colours:
            branches.insert(2, branch("colors", [f"{KEY_AT} {ser} colors"]))
        if mic:
            branches.insert(2, branch("redraw", [f"{KEY_AT} {ser} redraw 1500"]))
        for name, script in reversed(levels):
            branches.insert(2, branch(name, script))
        if turn:
            branches.insert(2, branch("turn", turn))
        if steps:
            branches.insert(2, branch("key", steps))
        branches.append({"name": "idle", "seconds": shot, "screenshot": "idle.png", "stdout": "idle.out",
                         "stderr": "idle.err"})
        press = (steps or turn) and ("the keys" if steps else "") + (" and " if steps and turn else "") + ("the knob" if turn else "")
    with open(os.path.join(d, "branches.jsonl"), "w") as f:
        f.write("".join(json.dumps(x) + "\n" for x in branches))
    # a WiFi co-processor runs its own firmware: the C6's ESP-Hosted slave, if there is one
    coproc = b.get("wiring", {}).get("coprocessor")
    cp_image = coproc and os.environ.get("COPROCESSOR_IMAGE",
                                         os.path.join(ROOT, ".target", "coprocessor", f"{coproc['soc']}.bin"))
    extra = ["--coprocessor", cp_image] if cp_image and os.path.exists(cp_image) else []
    t0 = time.time()
    p = subprocess.run([M5EMU, "--device", dev, "--no-web", "--fast", "--no-internet", "--seed", "1",
                        "--epoch", "1766000000", "--debug", "i2c", *extra, "--branches", "branches.jsonl",
                        os.path.abspath(image)],
                       cwd=d, capture_output=True, text=True)
    wall = time.time() - t0
    if p.returncode != 0:
        errs.append(f"m5emu exited {p.returncode}: {p.stderr.strip()[-400:]}")
    console = open(os.path.join(d, "console.log"), errors="replace").read() if os.path.exists(os.path.join(d, "console.log")) else ""
    report = open(os.path.join(d, "report.txt"), errors="replace").read() if os.path.exists(os.path.join(d, "report.txt")) else ""
    plain = re.sub(r"\x1b\[[0-9;]*m", "", console)
    # ---- boot
    if "PANIC" in plain or "panicked" in plain:
        errs.append("a panic in the console")
    m = re.search(r"boot: (.+) up at t=(\d+) ms", plain)
    if m:
        out.append(f"boot: {m.group(1)} up at {m.group(2)} ms")
        if m.group(1) != st["name"]:
            errs.append(f"it takes itself for {m.group(1)}")
    else:
        errs.append("no boot line")
    # ---- the co-processor: its start-up event and its WiFi as a station
    if coproc:
        m = re.search(r"wifi: co-processor up, MAC ([0-9a-f:]+)", plain)
        if extra:
            out.append(f"co-processor: {'up, MAC ' + m.group(1) if m else 'not up'}")
            if not m:
                errs.append("the co-processor did not come up")
        else:
            out.append(f"co-processor: no image ({cp_image}): not run")
    # ---- I2C: every part with an address on an I2C bus answered
    i2c = {bus["id"] for bus in b.get("wiring", {}).get("bus", []) if bus.get("kind") == "i2c"}
    want = {v["address"] for v in parts.values() if v.get("bus") in i2c and "address" in v}
    # (`--debug i2c`: every start condition; an address nobody holds is "(no device)")
    acked = {int(a, 16) for a in re.findall(r"\[i2c\] start addr 0x([0-9a-f]{2}) [RW] \(pins", report)}
    missing = sorted(want - acked)
    out.append(f"I2C: {len(want) - len(missing)} of {len(want)} chips answered" + (f"; not {', '.join(hex(a) for a in missing)}" if missing else ""))
    # (an IMU, a current monitor, a fuel gauge, a charger, a sensor, a camera, an RTC or a
    # co-processor the station never reads may stay silent)
    quiet = {v["address"] for v in parts.values() if v.get("chip") in ("bmi270", "mpu6886", "icm_42607_p", "qmi8658", "qma6100p", "sc7a20", "ina3221", "bq27220", "sy6970", "shtc3", "aht20", "ltr_303als", "ov2640", "ov5640", "gc2145", "gc0308", "ltr553", "rx8130ce", "stm32g030", "stm8", "lsm6ds3tr_c", "ina226", "sc2336") and "address" in v}
    if set(missing) - quiet:
        errs.append(f"I2C chips did not answer: {', '.join(hex(a) for a in sorted(set(missing) - quiet))}")
    # ---- the first screen: drawn (no colour covers 99.5 % of it) and the same 1.5 s later
    try:
        _, _, a = png_pixels(os.path.join(d, "a.png"))
        _, _, bb = png_pixels(os.path.join(d, "b.png"))
        count = {}
        for row in a:
            for px in row:
                count[px] = count.get(px, 0) + 1
        total = len(a) * len(a[0])
        drawn = total - max(count.values())
        diff = sum(1 for ra, rb in zip(a, bb) for x, y in zip(ra, rb) if x != y)
        out.append(f"screen: {len(count)} colours, {100 * drawn / total:.1f} % drawn; {diff} pixels changed in 1.5 s")
        # (0.5 % of the screen, at most what that is on 320 x 240: a large glass's first
        # screen draws as many pixels as a small one's)
        if drawn < min(total // 200, 384):
            errs.append("the screen is blank")
        if diff > len(a) * len(a[0]) // 50:
            errs.append(f"the screen is not stable ({diff} pixels changed)")
        # a round glass: nothing drawn outside the inscribed circle (2 px of the rim aside)
        if screen.get("corner_radius", 0) * 2 >= min(w, h):
            cx, cy, r = (w - 1) / 2, (h - 1) / 2, min(w, h) / 2 + 2
            outside = [px for y, row in enumerate(a) for x, px in enumerate(row) if (x - cx) ** 2 + (y - cy) ** 2 > r * r]
            lit = sum(1 for px in outside if px != outside[0])
            out.append(f"round: {lit} of {len(outside)} pixels outside the circle differ from its corner")
            if lit > len(outside) // 100:
                errs.append(f"drawn outside the round glass ({lit} pixels)")
        if colours:
            seen = bars(os.path.join(d, "colors.png"), [w, h], rotation)
            out.append("colours: " + ("as named" if seen == BARS else " | ".join(" ".join(c) for c in seen)))
            if seen != BARS:
                errs.append("the colour test's bars are not where and as they are named")
        if press:
            def changed(x, y):
                _, _, p = png_pixels(os.path.join(d, x))
                _, _, q = png_pixels(os.path.join(d, y))
                return sum(1 for rp, rq in zip(p, q) for u, v in zip(rp, rq) if u != v)
            pairs = ([("idle.png", "key.png", "the keys")] if steps else []) + \
                ([("key.png" if after else "idle.png", "turn.png", "the knob")] if turn else [])
            def logged(x):
                with open(os.path.join(d, x), errors="replace") as f:
                    return sum(1 for line in f if not line.startswith("[emu]"))
            for x, y, what in pairs:
                moved = changed(x, y)
                out.append(f"input: {what}: {moved} pixels changed")
                # (a keypad's key beside touch may act without a new picture, as a rescan of
                # the networks: what the station logged then)
                more = logged("key.out") - logged("idle.out") if keypad and what == "the keys" else 0
                if more > 0:
                    out.append(f"input: {what}: the station logged {more} lines more")
                if moved < 50 and more <= 0:
                    errs.append(f"the screen did not answer {what}")
        if levels:
            def light(x):
                _, _, p = png_pixels(os.path.join(d, x))
                return sum(sum(px) for row in p for px in row) / (len(p) * len(p[0]) * 3)
            lit, dim, dark = light("idle.png"), light("dim.png"), light("dark.png")
            out.append(f"brightness: mean level {lit:.1f} lit, {dim:.1f} dimmed, {dark:.1f} off")
            if not 0.05 * lit < dim < 0.6 * lit:
                errs.append("the panel's brightness did not dim the screen")
            if dark > 0.5:
                errs.append("the panel's brightness did not darken the screen")
    except (OSError, AssertionError, zlib.error) as e:
        errs.append(f"no screenshot: {e}")
    # ---- the microphone heard 1 kHz: ~2000 zero crossings in a second
    m = list(re.finditer(r"bringup: mic: (\S+): (\d+) samples in \d+ ms .*rms (\d+) \((-?\d+) dBFS\), zero crossings (\d+)", plain))
    # (the second recording; m5emu prints an S3's UART0 twice: a UART console's lines come twice)
    m = m[-1] if len(m) >= 2 else None
    if m:
        n, rms, zc = int(m.group(2)), int(m.group(3)), int(m.group(5))
        hz = zc / 2 / max(n / 16000, 1e-3)
        out.append(f"microphone: {n} samples, {m.group(4)} dBFS, {hz:.0f} Hz")
        if n < 15000 or rms < 100 or not 900 <= hz <= 1100:
            errs.append(f"the microphone did not hear the 1 kHz tone ({hz:.0f} Hz, rms {rms})")
    elif audio.get("mic"):
        errs.append("no microphone result")
    # ---- the audio beside the UI: whole screens drawn while the microphone records
    if mic:
        with open(os.path.join(d, "redraw.out"), errors="replace") as f:
            m = re.search(r"bringup: redraw: (\d+) screens in (\d+) ms, microphone (\w+) .*waited (\d+) ms at most, (\d+) restarts", f.read())
        if m:
            out.append(f"redraw: {m.group(1)} whole screens in {m.group(2)} ms: the audio waited {m.group(4)} ms at most, {m.group(5)} restarts")
            if m.group(3) != "on":
                errs.append("redraw: the microphone did not run")
            if int(m.group(4)) > AUDIO_WAIT_MS[soc] or m.group(5) != "0":
                errs.append(f"the UI held the audio up for {m.group(4)} ms (at most {AUDIO_WAIT_MS[soc]}; {m.group(5)} DMA restarts)")
        else:
            errs.append("no redraw result")
    # ---- the reference carries the speaker's signal
    if reference:
        m = re.search(r"bringup: duplex: .*reference (-?[\d.]+|-inf) dBFS \(peak (\d+)\)", plain)
        if m:
            out.append(f"reference: {m.group(1)} dBFS (peak {m.group(2)}) while the speaker played 1 kHz")
            if int(m.group(2)) < 500:
                errs.append("the reference slot is silent while the speaker plays")
        else:
            errs.append("no duplex result")
    # ---- the speaker played: m5emu's host speaker, what came out of the parts on the audio
    # output's lines (codec, DAC, amplifier; silent while an amplifier is off)
    if audio.get("speaker"):
        m = re.search(r"\[emu\] host speaker: (.+)", report)
        out.append(f"speaker: {m.group(1) if m else 'nothing played'}")
        if not m or m.group(1).endswith("silent"):
            errs.append("the speaker played nothing")
    # ---- touch
    if touch:
        t = parts[touch]
        # (a UART console's lines come twice on an S3)
        read = [(int(x), int(y)) for x, y in dict.fromkeys(
            re.findall(r"touch: down at (\d+) (\d+)", plain[plain.find("bringup: duplex"):] if reference else plain))]
        at = f"taps at {taps} read as {read}"
        out.append(f"touch: {'answered' if t['address'] in acked else 'silent'} at {hex(t['address'])}; {at}")
        # (a chip's coarser steps aside)
        if len(read) != len(taps) or any(abs(a - x) > w // 50 or abs(b - y) > h // 50 for (a, b), (x, y) in zip(read, taps)):
            errs.append(f"touch: {at}")
    emu = re.search(r"\[emu\] ([\d.]+) s emulated", report)
    out.append(f"run: {wall:.1f} s wall for {emu.group(1) if emu else '?'} s emulated ({len(branches)} branches)")
    with open(os.path.join(d, "result.txt"), "w") as f:
        f.write("\n".join(out + [f"FAIL: {e}" for e in errs]) + "\n")
    return out, errs, wall


def test(id, image):
    """One board: (its report, its failures)."""
    flash = with_id(image, id)
    try:
        out, errs, wall = run(id, flash)
    finally:
        os.remove(flash)
    lines = [f"== {id} on {image}: {'FAIL' if errs else 'ok'} ({wall:.1f} s)", *(f"   {x}" for x in out), *(f"   FAIL: {e}" for e in errs)]
    return "\n".join(lines), errs


def main():
    args = sys.argv[1:]
    no_build = "--no-build" in args
    jobs = 1
    if "--jobs" in args:
        i = args.index("--jobs")
        jobs = int(args[i + 1])
        del args[i:i + 2]
    names = [a for a in args if a != "--no-build"]
    boards_of = images()
    image_of = {id: image for image, ids in boards_of.items() for id in ids}
    if unknown := [n for n in names if n not in image_of and n not in boards_of]:
        sys.exit(f"boards.py: no board and no image {' '.join(unknown)}")
    ids = [id for n in names or boards_of for id in boards_of.get(n, [n])]
    if not no_build:
        for image in dict.fromkeys(image_of[id] for id in ids):
            build(image)
    failed = {}
    with concurrent.futures.ProcessPoolExecutor(jobs) as pool:
        for id, (text, errs) in zip(ids, pool.map(test, ids, [image_of[id] for id in ids])):
            print(text, flush=True)
            if errs:
                failed[id] = errs
    if path := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(path, "a") as f:
            f.write(f"### {len(ids) - len(failed)} of {len(ids)} boards ok\n\n")
            f.writelines(f"- {id}: {'; '.join(errs)}\n" for id, errs in failed.items())
    if os.environ.get("GITHUB_ACTIONS"):
        print("\n".join(f"::error::{id} smoke test: {e}" for id, errs in failed.items() for e in errs))
    if failed:
        sys.exit(f"failed: {' '.join(failed)}")


if __name__ == "__main__":
    main()

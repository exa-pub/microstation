#!/usr/bin/env python3
"""A smoke test of a board's image in m5emu: it boots, its I2C chips answer, the first screen is
drawn and stays (on a round glass inside its circle), a key press or a knob's turn changes it
(without a screen: the status light moves, its LEDs take frames, and a key press changes it),
an AMOLED's own brightness dims and darkens it, the microphone hears a tone, the speaker
plays (what its codec, DAC or amplifier puts out reaches the host), and where the speaker's signal
is wired back to the ADC (board loopback) or the codec returns it (codec-internal), the reference
carries what the speaker plays. A WiFi co-processor (the ESP32-P4's C6) comes up when its firmware
is there: $COPROCESSOR_IMAGE, else .target/coprocessor/<soc>.bin (an ESP-Hosted slave).

    python3 tests/boards.py BOARD...            # build each board's bring-up image, then run it
    python3 tests/boards.py --no-build BOARD... # the images built last time
    python3 tests/boards.py all                 # every board under boards/

The image is the bring-up build (`--features bringup`: its console records the microphone);
it lands in .target/boards/<id>.bin, built in one target directory per chip
(.target/boards/fw-<chip>, or $CARGO_TARGET_DIR). One emulator run per board: m5emu boots once
and forks a branch per check (`--branches`), headless, `--fast`, without network, with a fixed
seed and clock. The board's wiring is compared with m5emu's first (`tools/boarddesc/m5emu.py
verify`): a difference fails the board. Needs m5emu ($M5EMU, default
`.target/m5emu/target/release/m5emu` of this checkout or the main one); on the S3 its I2C model
must read RESP_REC = 1 after an acknowledged transfer, as the silicon does for esp-hal, and its
UART must clear UART_ID's REG_UPDATE (a board with its console on UART0) (both proposed
upstream; `tools/ci/m5emu.sh DIR` builds that m5emu). Evidence:
tests/evidence/boards/<id>/ (screenshots, console, the emulator's report, result.txt).
"""
import json, os, re, struct, subprocess, sys, time, tomllib, zlib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "tools", "boarddesc"))
import m5emu  # noqa: E402

M5EMU = m5emu.m5emu_path()
OUT = os.path.join(ROOT, ".target", "boards")
EVIDENCE = os.path.join(ROOT, "tests", "evidence", "boards")
# emulated seconds: two screenshots of the first screen, then the microphone, the speaker (with
# the reference), a tap; the end
SHOT_A, SHOT_B, MIC_AT, DUPLEX_AT, TAP_AT, END = 7.0, 8.5, 9.0, 11.0, 15.0, 16.0
# the keys' and the knob's branches: a press (or a detent) at KEY_AT, the screen at KEY_SHOT
# (after the next screen's set-up), against a branch without either
KEY_AT, KEY_SHOT = 8.6, 11.0
# a headless board's light: the bring-up console's `shot` of its pixels this long after the key
LIGHT_SHOTS = [0.3 + 0.25 * k for k in range(6)]


def board(id):
    with open(os.path.join(ROOT, "boards", id, "board.toml"), "rb") as f:
        return tomllib.load(f)


def build(id, soc):
    os.makedirs(OUT, exist_ok=True)
    env = dict(os.environ, OUT=os.path.join(OUT, f"{id}.bin"))
    env.setdefault("CARGO_TARGET_DIR", os.path.join(OUT, f"fw-{soc}"))
    t0 = time.time()
    # (the P4's bring-up image: the console's probes; the bench is the other chips' radio's)
    extra = ["--features", "console-probe" if soc == "esp32p4" else "bringup"]
    subprocess.run([os.path.join(ROOT, "firmware", "build.sh"), id] + extra,
                   env=env, check=True, stdout=subprocess.DEVNULL)
    return time.time() - t0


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


def run(id, image):
    b = board(id)
    dev, soc = b["board"]["m5emu"], b["chip"]["soc"]
    st = b["station"]
    audio, screen, touch = st.get("audio", {}), st.get("screen"), st.get("input", {}).get("touch")
    parts = {p["id"]: p for p in b.get("wiring", {}).get("part", [])}
    d = os.path.join(EVIDENCE, id)
    os.makedirs(d, exist_ok=True)
    out, errs = [], []
    # ---- the wiring against m5emu's
    diffs, notes, summary = m5emu.verify(id)
    out.append(f"wiring: {summary.split(': ', 1)[1]}")
    out += [f"  note: {n}" for n in notes]
    errs += [f"wiring: {x}" for x in diffs]
    w, h = screen["pixels"] if screen else (0, 0)
    # the console's lines: m5emu's `serial` is an S3's USB port (and the ESP32's UART0)
    ser = "uart0" if soc == "esp32s3" and st.get("console") == "uart" else "serial"
    # the first recording starts the codec (whose start is muted for its settling), the second
    # runs on it: 1 kHz at -26 dBFS for the microphones meanwhile
    script = [f"{MIC_AT} {ser} mic 300", f"{MIC_AT + 0.05} {ser} mic 1000", f"{MIC_AT} mic 1000 1.8 0.05"]
    reference = audio.get("echo_ref") in ("board-loopback", "codec-internal")
    if reference:
        script.append(f"{DUPLEX_AT} {ser} duplex 2")
    elif audio.get("speaker"):
        # 1 kHz at 24 kHz, the rate of a call's downlink
        script.append(f"{DUPLEX_AT} {ser} spk 24000 1000 600")
    if touch:
        # a tap on the top edge, where no screen has a control
        script += [f"{TAP_AT} touch {w // 2} 2 1", f"{TAP_AT + 0.2} touch {w // 2} 2 0"]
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
    shot = KEY_SHOT + 2 if screen and screen.get("refresh") == "slow" else KEY_SHOT
    # without a screen: the light, and its talk key pressed once
    light = None if screen else st.get("light")
    light_shots = [f"{KEY_AT + t:.2f} {ser} shot" for t in LIGHT_SHOTS] if light else []
    if light and keys:
        steps = tap(keys[0], KEY_AT, 150)
    # (a keypad's keys are read beside a touch panel)
    keypad = any("keypad" in k for k in keys)
    if screen and (knob or not touch or keypad):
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
    round_ = bool(screen) and screen.get("corner_radius", 0) * 2 >= min(screen.get("pixels", [1, 1]))
    after = screen and knob and not round_ and steps
    at = KEY_AT + 1.0 if after else KEY_AT
    named = next((k["encoder"] for k in wkeys if k["id"] == st.get("input", {}).get("knob")), None)
    detent = [f"{at + 0.002 * i:.3f} gpio {named[p]} {l}" for i, (p, l) in
              enumerate([(0, 0), (1, 0), (0, 1), (1, 1)])] if named else [f"{at} knob cw 1"]
    turn = ((steps if after else []) + detent) if screen and knob else []
    # an AMOLED's brightness (the panel's WRDISBV): the backlight levels the dimming sets
    panel = bool(screen and screen.get("backlight") == "panel")
    levels = [("dim", [f"{KEY_AT} {ser} screen dim"]), ("dark", [f"{KEY_AT} {ser} screen off"])] if panel else []
    press = None
    # (a headless board without a key still gets its light's shots: korvo-1)
    if steps or turn or levels or light_shots:
        def branch(name, script):
            with open(os.path.join(d, f"{name}.txt"), "w") as f:
                f.write("\n".join(script) + "\n")
            return {"name": name, "seconds": shot, "script": f"{name}.txt", "screenshot": f"{name}.png",
                    "stdout": f"{name}.out", "stderr": f"{name}.err"}
        # (in the order they fork from the trunk: at their first action, or their end)
        for name, script in reversed(levels):
            branches.insert(2, branch(name, script))
        if turn:
            branches.insert(2, branch("turn", turn))
        if steps:
            branches.insert(2, branch("key", steps + light_shots))
        if light_shots:
            # (its shots come before the trunk's microphone: before the main branch)
            branches.insert(next(i for i, x in enumerate(branches) if x["name"] == "main"), branch("idle", light_shots))
        else:
            branches.append({"name": "idle", "seconds": shot, "screenshot": "idle.png", "stdout": "idle.out",
                             "stderr": "idle.err"})
        press = ("the keys" if steps else "") + (" and " if steps and turn else "") + ("the knob" if turn else "")
    if not screen:
        for x in branches:
            x.pop("screenshot", None)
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
    # ---- I2C: every part with an address on an I2C bus answered (the P4's station drives none
    # of its parts yet)
    bare = soc == "esp32p4"
    i2c = {bus["id"] for bus in b.get("wiring", {}).get("bus", []) if bus.get("kind") == "i2c"}
    want = {v["address"] for v in parts.values() if v.get("bus") in i2c and "address" in v and not bare}
    # (`--debug i2c`: every start condition; an address nobody holds is "(no device)")
    acked = {int(a, 16) for a in re.findall(r"\[i2c\] start addr 0x([0-9a-f]{2}) [RW] \(pins", report)}
    missing = sorted(want - acked)
    out.append(f"I2C: {len(want) - len(missing)} of {len(want)} chips answered" + (f"; not {', '.join(hex(a) for a in missing)}" if missing else ""))
    # (an IMU, a current monitor, a fuel gauge, a charger, a sensor, a camera, an RTC or a
    # co-processor the station never reads may stay silent)
    quiet = {v["address"] for v in parts.values() if v.get("chip") in ("bmi270", "mpu6886", "icm_42607_p", "qmi8658", "qma6100p", "sc7a20", "ina3221", "bq27220", "sy6970", "shtc3", "aht20", "ltr_303als", "ov2640", "ov3660", "ov5640", "gc2145", "gc0308", "ltr553", "rx8130ce", "stm32g030", "stm8") and "address" in v}
    if set(missing) - quiet:
        errs.append(f"I2C chips did not answer: {', '.join(hex(a) for a in sorted(set(missing) - quiet))}")
    # ---- the first screen: drawn (no colour covers 99.5 % of it) and the same 1.5 s later
    try:
        if not screen:
            raise LookupError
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
    except LookupError:
        out.append("screen: none the firmware drives")
        if light:
            light_checks(d, b, light, report, press, out, errs)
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
        out.append(f"touch: {'answered' if t['address'] in acked else 'silent'} at {hex(t['address'])}")
    emu = re.search(r"\[emu\] ([\d.]+) s emulated", report)
    out.append(f"run: {wall:.1f} s wall for {emu.group(1) if emu else '?'} s emulated ({len(branches)} branches)")
    with open(os.path.join(d, "result.txt"), "w") as f:
        f.write("\n".join(out + [f"FAIL: {e}" for e in errs]) + "\n")
    return out, errs, wall


def light_shots(path):
    """-> the `shot` dumps in a console log: each a list of RGB565 pixels."""
    shots, cur = [], []
    for line in open(path, errors="replace").read().splitlines():
        line = re.sub(r"\x1b\[[0-9;]*m", "", line).strip()
        if not line.startswith("#S "):
            continue
        body = line[3:]
        if body.startswith("end"):
            data, px = bytes.fromhex("".join(cur)), []
            for k in range(0, len(data) - 2, 3):
                px += [data[k + 1] << 8 | data[k + 2]] * data[k]
            shots.append(px)
            cur = []
        else:
            cur.append(body)
    return shots


def hue(px):
    """A pixel's colour in a word."""
    r, g, b = (px >> 11) * 255 // 31, (px >> 5 & 63) * 255 // 63, (px & 31) * 255 // 31
    if max(r, g, b) < 24:
        return "off"
    if r > 2 * g and r > 2 * b:
        return "red"
    if r > b and g > b and r >= g:
        return "amber"
    if b > r and b >= g:
        return "blue"
    if g > r and g > b:
        return "green"
    return "white"


def light_checks(d, b, light, report, press, out, errs):
    """A headless board: its light moves (setup waits for the user), a key press changes it, and
    a strip's LEDs took the frames."""
    idle = light_shots(os.path.join(d, "idle.out")) if os.path.exists(os.path.join(d, "idle.out")) else []
    key = light_shots(os.path.join(d, "key.out")) if press and os.path.exists(os.path.join(d, "key.out")) else []
    words = lambda shots: " ".join("/".join(sorted({hue(p) for p in s})) for s in shots)
    out.append(f"light: idle {words(idle) or 'no shots'}")
    if len(idle) < len(LIGHT_SHOTS):
        errs.append(f"the light: {len(idle)} of {len(LIGHT_SHOTS)} shots")
    elif len({tuple(s) for s in idle}) < 2:
        errs.append("the light does not move while setup waits")
    if press:
        out.append(f"light: key  {words(key) or 'no shots'}")
        if not key or key == idle:
            errs.append("the light did not answer the key")
    if "strip" in light:
        m = re.search(rf"\[emu\] leds {re.escape(light['strip'])}: (\d+) refreshes", report)
        n = int(m.group(1)) if m else 0
        out.append(f"leds: {n} frames reached the {light['strip']}")
        if n < 2:
            errs.append(f"the {light['strip']}'s LEDs took no frames")


def main():
    args = sys.argv[1:]
    no_build = "--no-build" in args
    ids = [a for a in args if not a.startswith("--")]
    if ids == ["all"] or not ids:
        ids = sorted(os.listdir(os.path.join(ROOT, "boards")))
    failed = []
    for id in ids:
        soc = board(id)["chip"]["soc"]
        image = os.path.join(OUT, f"{id}.bin")
        if not no_build:
            secs = build(id, soc)
            print(f"== {id}: built in {secs:.0f} s")
        out, errs, wall = run(id, image)
        print(f"== {id}: {'FAIL' if errs else 'ok'} ({wall:.1f} s)")
        for line in out:
            print(f"   {line}")
        for e in errs:
            print(f"   FAIL: {e}")
        if errs:
            failed.append(id)
    if failed:
        sys.exit(f"failed: {' '.join(failed)}")


if __name__ == "__main__":
    main()

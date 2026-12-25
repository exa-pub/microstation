#!/usr/bin/env python3
"""A board starts cleanly after every kind of reset it can go through, in m5emu: a panic's restart
and the watchdog's, each out of the main thread and out of another (what the CPU's registers hold
at the next start differs), with the cause of each in the next boot's log.

    python3 tests/reset_board.py                              # build, then run (the Core2 v1.3)
    STATION_BOARD=epaper-1in54-v2 python3 tests/reset_board.py --no-build

The Core2 is the stricter run: m5emu keeps the thread pointer over an ESP32's reset, and clears it
on the S3, as the chip does. Needs m5emu ($M5EMU, tools/ci/m5emu.sh). About a minute. Evidence:
tests/evidence/reset_board/<id>/."""
import os, re, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "tests", "harness"))
sys.path.insert(0, os.path.join(ROOT, "tools", "boarddesc"))
import board  # noqa: E402
import m5emu  # noqa: E402
os.environ.setdefault("M5EMU", m5emu.m5emu_path())
os.environ["STATION_CONSOLE"] = board.CONSOLE
from m5emu_harness import Emu  # noqa: E402

IMAGE = os.path.join(ROOT, ".target", "reset-board", f"{board.ID}.bin")
EVIDENCE = os.path.join(ROOT, "tests", "evidence", "reset_board", board.ID)
RESETS = [(f"{how}{where}", cause) for where in ("", " thread") for how, cause in (("panic", "CoreSw"), ("hang", "CoreRtcWdt"))]


def build():
    env = dict(os.environ, STATION_API_BASE="off", STATION_UPDATE_URL="off", STATION_DIM="off", OUT=IMAGE)
    env.setdefault("CARGO_TARGET_DIR", os.path.join(ROOT, ".target", "boards", f"fw-{board.SOC}"))
    os.makedirs(os.path.dirname(IMAGE), exist_ok=True)
    subprocess.run([os.path.join(ROOT, "firmware", "build.sh"), board.ID, "--features", "console-probe"],
                   env=env, check=True, stdout=subprocess.DEVNULL)


def run():
    notes, pos = [], 0
    with Emu([IMAGE], device=board.DEVICE, args=["--seed", "1", *board.EMU_ARGS], log_path=os.path.join(EVIDENCE, "console.log")) as emu:
        def log():
            return re.sub(r"\x1b\[[0-9;]*m", "", bytes(emu.uart).decode(errors="replace"))

        def wait(pattern, panics=0):
            """The next match; no more than `panics` panics before it."""
            nonlocal pos
            end = time.time() + 300
            while True:
                text = log()
                m = re.compile(pattern).search(text, pos)
                if text.count("= PANIC =", pos, m.end() if m else len(text)) > panics:
                    sys.exit(f"FAIL {board.ID}: a panic before {pattern!r}:\n{text[pos:][:3000]}")
                if m:
                    pos = m.end()
                    return m
                if time.time() > end:
                    sys.exit(f"FAIL {board.ID}: no {pattern!r}; tail:\n{text[-2500:]}")
                time.sleep(0.1)

        wait(r"watchdog: on")
        for command, cause in RESETS:
            emu.sleep_emu(2, timeout=120)
            emu.serial(command)
            wait(r"requested on the console|this core stops here", panics=1)
            got = wait(r"boot: reset cause Some\((\w+)\)").group(1)
            notes.append(f"{command}: {got}")
            if got != cause:
                sys.exit(f"FAIL {board.ID}: after {command!r} the boot says {got}, not {cause}")
            wait(r"watchdog: on")
        emu.sleep_emu(5, timeout=120)
        if "= PANIC =" in log()[pos:]:
            sys.exit(f"FAIL {board.ID}: a panic after the last reset")
    return notes


def main():
    if "--no-build" not in sys.argv:
        build()
    shutil.rmtree(EVIDENCE, ignore_errors=True)
    os.makedirs(EVIDENCE)
    text = "\n".join([f"{board.ID} ({board.SOC})", *run(), "reset_board: ok"])
    with open(os.path.join(EVIDENCE, "result.txt"), "w") as f:
        f.write(text + "\n")
    print(text)


if __name__ == "__main__":
    main()

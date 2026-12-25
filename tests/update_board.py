#!/usr/bin/env python3
"""An update over the air on any board, in m5emu: the station finds its board in the release's
manifest, downloads the package named for it over WiFi, installs it in the other slot, restarts into
it on trial and confirms it. One run per flash layout is enough (tests/e2e_update.py has the hard
cases, on the Core2): an S3 with 8, 16 and 32 MB, a P4.

    STATION_BOARD=cores3 python3 tests/update_board.py              # build, then run
    STATION_BOARD=cores3 python3 tests/update_board.py --no-build

What else can happen, each with its own build:

    ... --crash              the new image panics at its start: the station goes back
    ... --moved p4-touch-rect    the board is in another image now (any name that
                             tools/boarddesc/src/image.rs reads): the manifest leads there
    ... --wrong s3-oled      the manifest and the package name an image that does not hold the board:
                             it goes back at once, and is not tried again
    ... --missing            the manifest does not name the board: nothing is offered
    ... --from old.bin       from a merged image built before v0.6.0 (version 1.4.0, with the
                             environment below), which reads its board's own manifest

The release files are firmware/release.sh's, on a server laid out as GitHub's releases, redirects
included. The manifest also has a newer version for other boards. WiFi comes from the console
(`console-join`). Needs m5emu ($M5EMU, tools/ci/m5emu.sh) and for a P4 its co-processor's firmware
(tests/harness/board.py). About five minutes. Evidence: tests/evidence/update_board/<id>/.
"""
import json, os, re, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "tests", "harness"))
sys.path.insert(0, os.path.join(ROOT, "tools", "boarddesc"))
import board  # noqa: E402
import m5emu  # noqa: E402
os.environ.setdefault("M5EMU", m5emu.m5emu_path())
os.environ["STATION_CONSOLE"] = board.CONSOLE
from m5emu_harness import Emu  # noqa: E402


def option(name):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else None


ID = board.ID
OLD, NEW = "1.4.0", "1.5.0"
CRASH, MISSING, WRONG, FROM = "--crash" in sys.argv, "--missing" in sys.argv, option("--wrong"), option("--from")
IMAGE = WRONG or option("--moved") or board.IMAGE      # the new release's image for the board
HOST = os.environ.get("STATION_TEST_HOST", "172.17.0.1")
PORT = int(os.environ.get("UPDATE_PORT", "18521"))
OUT = os.path.join(ROOT, ".target", "update-board", ID)
WWW = os.path.join(OUT, "www")
RELEASE = os.path.join(WWW, "releases", "download", f"v{NEW}")
EVIDENCE = os.path.join(ROOT, "tests", "evidence", "update_board", ID)
FWPACK = os.path.join(ROOT, ".target", "fwpack", "release", "fwpack")
AP_SSID, AP_PASSWORD = "M5EMU", "m5emu-wifi"   # m5emu's test access point
# the names of the manifest and of the package
MANIFEST, PACKAGE = (f"manifest-{ID}.json", ID) if FROM else ("manifest.json", IMAGE)


def build():
    env = dict(os.environ, STATION_API_BASE="off", STATION_TIME_HOST=HOST, STATION_TIME_PORT=str(PORT), STATION_TIME_PATH="/",
               STATION_UPDATE_URL=f"http://{HOST}:{PORT}/releases", STATION_UPDATE_FIRST_S="20", STATION_UPDATE_HEALTH_S="60",
               STATION_DIM="off")
    env.setdefault("CARGO_TARGET_DIR", os.path.join(ROOT, ".target", "boards", f"fw-{board.SOC}"))
    shutil.rmtree(OUT, ignore_errors=True)
    os.makedirs(OUT)
    firmware = os.path.join(ROOT, "firmware")
    subprocess.run([os.path.join(firmware, "release.sh"), IMAGE, f"v{NEW}", RELEASE], check=True, stdout=subprocess.DEVNULL,
                   env=dict(env, TEST_RELEASES=env["STATION_UPDATE_URL"], TEST_FEATURES="console-join",
                            STATION_TEST_CRASH_ON_TRIAL="1" if CRASH else ""))
    if WRONG:
        # (the package lies too; the manifest is made of it)
        pkg = os.path.join(RELEASE, f"{IMAGE}-{NEW}.gbfw")
        with open(pkg, "rb") as f:
            data = f.read()
        app = os.path.join(OUT, "app.bin")
        with open(app, "wb") as f:
            f.write(data[128 + int.from_bytes(data[12:16], "little"):])
        fwpack = lambda *args: subprocess.run([FWPACK, *args], check=True, stdout=subprocess.DEVNULL)
        fwpack("pack", "--image", app, "--chip", board.SOC, "--for", IMAGE, "--boards", ID, "-o", pkg)
        fwpack("manifest", "--base-url", f"{env['STATION_UPDATE_URL']}/download/v{NEW}", "-o",
               os.path.join(RELEASE, f"{IMAGE}-{NEW}.manifest.json"), pkg)
    if not FROM:
        subprocess.run([os.path.join(firmware, "build.sh"), ID, "--features", "console-join"], check=True, stdout=subprocess.DEVNULL,
                       env=dict(env, CARGO_PROFILE_RELEASE_DEBUG="0", STATION_FW_VERSION=OLD, OUT=os.path.join(OUT, f"{OLD}.bin")))


def publish():
    """The latest release's manifest: as it is, after a newer version for other boards."""
    latest = os.path.join(WWW, "releases", "latest", "download")
    os.makedirs(latest, exist_ok=True)
    if FROM:
        shutil.copy(os.path.join(RELEASE, MANIFEST), latest)
    else:
        with open(os.path.join(RELEASE, f"{IMAGE}-{NEW}.manifest.json")) as f:
            m = json.load(f)
        r = m["releases"][0]
        if MISSING:
            r["boards"].remove(ID)
        # (long: the station reads it in pieces)
        m["releases"].insert(0, dict(r, image="other", version="1.6.0", url="not-for-you.gbfw", boards=[f"other-{i}" for i in range(500)]))
        with open(os.path.join(latest, MANIFEST), "w") as f:
            json.dump(m, f)
    return os.path.getsize(os.path.join(RELEASE, f"{PACKAGE}-{NEW}.gbfw"))


REQUESTS = os.path.join(EVIDENCE, "requests.log")


def finish(size, written):
    """What the server saw: the manifest per check, the package once, whole (or never)."""
    with open(REQUESTS) as f:
        served = [(p.removeprefix("/assets/releases/"), int(s)) for p, s in re.findall(r"^GET (\S+?)\?\S* status=200 sent=(\d+)", re.sub(r" from=0", "", f.read()), re.M)]
    checks = [n for p, n in served if p == f"latest/download/{MANIFEST}"]
    packages = [x for x in served if x[0] != f"latest/download/{MANIFEST}"]
    want = [] if MISSING else [(f"download/v{NEW}/{PACKAGE}-{NEW}.gbfw", size)]
    if packages != want or not checks or (WRONG or CRASH) and len(checks) < 2:
        sys.exit(f"FAIL {ID}: the server saw {served}, wanted {want}")
    return [f"          {len(checks)} x {MANIFEST} ({checks[0]} bytes)", *(f"          {p}: {n} bytes, {written} written" for p, n in packages)]


def run():
    size = publish()
    server = subprocess.Popen([sys.executable, os.path.join(ROOT, "crates", "fwupdate", "emu", "serve.py"), WWW, "--port", str(PORT),
                               "--bind", HOST, "--redirects", "--log", REQUESTS], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    slot = "%#x" % board.PARTITIONS["ota_1"][0]
    notes, pos = [], 0
    try:
        with Emu([FROM or os.path.join(OUT, f"{OLD}.bin")], device=board.DEVICE, args=["--seed", "1", *board.EMU_ARGS],
                 log_path=os.path.join(EVIDENCE, "console.log")) as emu:
            def wait(pattern, timeout=600):
                nonlocal pos
                rx, end = re.compile(pattern), time.time() + timeout
                while True:
                    log = re.sub(r"\x1b\[[0-9;]*m", "", bytes(emu.uart).decode(errors="replace"))
                    if m := rx.search(log, pos):
                        pos = m.end()
                        notes.append(f"{emu.emu_time():6.1f} s  {m.group(0).strip()}")
                        return m
                    if server.poll() is not None or time.time() > end:
                        sys.exit(f"FAIL {ID}: no {pattern!r}; tail:\n{log[-2500:]}")
                    time.sleep(0.1)

            wait(rf"boot: slot ota_0, firmware {re.escape(OLD)}")
            if board.EMU_ARGS:
                wait(r"wifi: co-processor up")
            else:
                emu.sleep_emu(5, timeout=300)
            emu.serial(f"join {AP_SSID}")
            wait(r"send the password as the next line")
            emu.serial(AP_PASSWORD)
            wait(r'wifi: connected ssid="M5EMU"')
            if MISSING:
                emu.sleep_emu(40, timeout=900)
                emu.serial("fwupdate check")
                wait(r"console: up to date")
                emu.serial("fwupdate status")
                wait(rf"console: version: {re.escape(OLD)}")
                return notes + finish(size, 0)
            written = int(wait(r"update: writing (\d+) bytes").group(1))
            wait(rf"fwupdate: {re.escape(NEW)} staged in ota_1", timeout=1800)
            wait(rf"update: restarting into {re.escape(NEW)}")
            wait(rf"boot: Loaded app from partition at offset {slot}")
            if WRONG:
                wait(rf"boot: image {re.escape(IMAGE)}: not for board {ID}|boot: image {re.escape(IMAGE)}: no board id")
                wait(r"boot: going back to the previous firmware")
            else:
                wait(rf"boot: slot ota_1, firmware {re.escape(NEW)} on trial, boot 1 of 3")
                if not CRASH:
                    wait(rf"update: firmware {re.escape(NEW)} \({re.escape(IMAGE)}\) for {ID} in ota_1")
            if CRASH or WRONG:
                wait(rf"boot: slot ota_0, firmware {re.escape(OLD)}; update {re.escape(NEW)} \S+")
                wait(rf"fwupdate: firmware {re.escape(NEW)} .*; back on {re.escape(OLD)}")
            # (the network of the settings, not asked for again)
            wait(r'wifi: connected ssid="M5EMU"')
            if CRASH or WRONG:
                # the checks after it leave the package alone
                emu.sleep_emu(60, timeout=900)
            else:
                wait(rf"fwupdate: firmware {re.escape(NEW)} confirmed")
    finally:
        server.terminate()
        server.wait()
    return notes + finish(size, written)


def main():
    if "--no-build" not in sys.argv:
        build()
    shutil.rmtree(EVIDENCE, ignore_errors=True)
    os.makedirs(EVIDENCE)
    notes = run()
    text = "\n".join([f"{ID}, {board.IMAGE} -> {IMAGE} ({board.SOC}, {board.FLASH_SIZE >> 20} MB)", *notes, "update_board: ok"])
    with open(os.path.join(EVIDENCE, "result.txt"), "w") as f:
        f.write(text + "\n")
    print(text)


if __name__ == "__main__":
    main()

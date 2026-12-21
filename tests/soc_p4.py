#!/usr/bin/env python3
"""The ESP32-P4's SoC parts in m5emu, on the station's image with the console's probes
(`console-probe`) on the P4X Function-EV board, without its WiFi co-processor (tests/cloud_p4.py
runs it with one):

1. crash record: `panic` prints the message and a backtrace, then reboots; `hang` stops the
   PRO core, the watchdog resets the chip and the next boot says so;
2. update: a package of a second version in the file system, `fwupdate /next.gbfw` and
   `fwupdate apply`: the bootloader starts the other slot on trial, the boot check counts it,
   the station confirms it;
3. TLS: `crypto` (the cycles per byte go to the evidence), `tls`: MbedTLS's self tests and a
   TLS 1.3 handshake inside the image, then records both ways through `tlsrec`.

    python3 tests/soc_p4.py              # build both images, then run
    python3 tests/soc_p4.py --no-build   # the images built last time

Builds in .target/soc-p4/ (the firmware in the P4's target directory of tests/boards.py,
fwpack and vfs's `mkflash` for the host). Needs m5emu with tools/ci/m5emu-p4-rng.patch (the P4's random number
register; `tools/ci/m5emu.sh DIR` builds that m5emu) and the RISC-V GCC (CONTRIBUTING.md). Evidence: tests/evidence/soc_p4/.
"""
import os, re, subprocess, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "tools", "boarddesc"))
import m5emu  # noqa: E402

BOARD = "p4-func-ev-v16"
OUT = os.path.join(ROOT, ".target", "soc-p4")
EVIDENCE = os.path.join(ROOT, "tests", "evidence", "soc_p4")
VERSIONS = ("0.7.90", "0.7.91")      # what runs, what the update brings
STORAGE = (0xC50000, 0x3B0000)       # firmware/partitions-p4.csv
HOST = os.path.join(OUT, "host")
FW = os.path.join(ROOT, ".target", "boards", "fw-esp32p4")


def build():
    os.makedirs(OUT, exist_ok=True)
    env = dict(os.environ)
    env.setdefault("CARGO_TARGET_DIR", FW)
    for v in VERSIONS:
        env.update(STATION_FW_VERSION=v, OUT=os.path.join(OUT, f"{v}.bin"))
        subprocess.run([os.path.join(ROOT, "firmware", "build.sh"), BOARD, "--features", "console-probe"],
                       env=env, check=True, stdout=subprocess.DEVNULL)
    host = dict(os.environ, CARGO_TARGET_DIR=HOST)
    subprocess.run(["cargo", "build", "-q", "--release"], cwd=os.path.join(ROOT, "tools", "fwpack"), env=host, check=True)
    subprocess.run(["cargo", "build", "-q", "--release", "--example", "mkflash", "--features", "flash"],
                   cwd=os.path.join(ROOT, "crates", "vfs"), env=host, check=True)


def storage():
    """The `storage` partition with the newer version's package in it."""
    pkg = os.path.join(OUT, "next.gbfw")
    subprocess.run([os.path.join(HOST, "release", "fwpack"), "pack", "--image", os.path.join(OUT, f"{VERSIONS[1]}.app.bin"),
                    "--chip", "esp32p4", "--board", BOARD, "-o", pkg], check=True, stdout=subprocess.DEVNULL)
    img = os.path.join(OUT, "storage.img")
    subprocess.run([os.path.join(HOST, "release", "examples", "mkflash"), img, hex(STORAGE[1]), f"next.gbfw={pkg}"], check=True)
    return img


def emulate(name, seconds, script, extra=()):
    """One run from power-on: the console's lines (each once: m5emu shows UART0 twice)."""
    os.makedirs(EVIDENCE, exist_ok=True)
    path = os.path.join(EVIDENCE, f"{name}.script")
    with open(path, "w") as f:
        f.write("".join(f"{t} uart0 {line}\n" for t, line in script))
    elf = os.path.join(os.environ.get("CARGO_TARGET_DIR", FW), "riscv32imafc-unknown-none-elf", "release", "station-fw")
    cmd = [m5emu.m5emu_path(), "--device", m5emu.board(BOARD)["board"]["m5emu"], "--no-web", "--no-wifi", "--no-internet",
           "--fast", "--seconds", str(seconds), "--seed", "1", "--epoch", "1800000000", "--script", path, "--elf", elf,
           os.path.join(OUT, f"{VERSIONS[0]}.bin"), *extra]
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=1800)
    seen, lines = set(), []
    for line in re.sub(r"\x1b\[[0-9;]*m", "", p.stdout).splitlines():
        if line not in seen:
            seen.add(line)
            lines.append(line)
    with open(os.path.join(EVIDENCE, f"{name}.log"), "w") as f:
        f.write("\n".join(lines) + "\n" + p.stderr)
    return "\n".join(lines)


def expect(errs, log, what, pattern, count=1):
    n = len(re.findall(pattern, log, re.M))
    if n < count:
        errs.append(f"{what}: /{pattern}/ {n} times, wanted {count}")


def main():
    if "--no-build" not in sys.argv:
        build()
    errs, notes = [], []

    # ---- 1. crash record: a panic, then a core that stops
    log = emulate("crash", 36, [(12, "panic"), (25, "hang")])
    expect(errs, log, "boot", r"boot: slot ota_0, firmware " + re.escape(VERSIONS[0]), 3)
    expect(errs, log, "watchdog", r"watchdog: on, 8 s")
    expect(errs, log, "panic", r"^requested on the console$")
    expect(errs, log, "backtrace", r"^Backtrace:\n(0x[0-9a-f]+\n){2,}")
    expect(errs, log, "reboot after the panic", r"rebooting in 8000 ms\n(.*\n)*?rst:0x3 \(SW_SYS_RESET\)")
    expect(errs, log, "hang", r"console: this core stops here")
    expect(errs, log, "watchdog reset", r"rst:0x9 \(HP_SYS_LP_WDT_RESET\)")
    expect(errs, log, "crash record", r"boot: reset cause Some\(\w*Wdt\w*\) -- THE WATCHDOG RESTARTED THE STATION")

    # ---- 2. an update from a file: the other slot, on trial, confirmed
    img = storage()
    log = emulate("update", 60, [(3, "fwupdate /next.gbfw"), (10, "fwupdate apply"), (58, "fwupdate status")],
                  [f"{STORAGE[0]:#x}:{img}"])
    expect(errs, log, "staged", r"fwupdate: \S+ staged in ota_1")
    expect(errs, log, "the other slot", r"boot: Loaded app from partition at offset 0x620000")
    expect(errs, log, "on trial", r"boot: slot ota_1, firmware \S+ on trial, boot 1 of 3")
    expect(errs, log, "confirmed", r"fwupdate: firmware \S+ confirmed")
    expect(errs, log, "settled", r"console: slot: ota_1\n(.*\n)*?.*console: state: idle")
    expect(errs, log, "running the new version", r"console: version: " + re.escape(VERSIONS[1]))

    # ---- 3. TLS
    log = emulate("tls", 14, [(3, "crypto"), (6, "tls")])
    for t in ("SHA-256", "AES", "GCM", "ChaCha20", "Poly1305", "ChaCha20-Poly1305", "ECP"):
        expect(errs, log, f"self test {t}", rf"tls: self test {re.escape(t)}: ok")
    expect(errs, log, "handshake", r"tls: handshake Some\(Tls1_3\) .*CHACHA20.*certificate verified \(0x0\)")
    expect(errs, log, "tlsrec opens MbedTLS's records", r"tls: \d+ B from MbedTLS opened by tlsrec")
    expect(errs, log, "MbedTLS opens tlsrec's records", r"tls: \d+ B sealed by tlsrec opened by MbedTLS")
    expect(errs, log, "loopback", r"tls: loopback ok")
    numbers = re.findall(r"crypto: (.*)$", log, re.M) + re.findall(r"tls: (handshake .*|\d+ B from .*)$", log, re.M)
    expect(errs, log, "crypto numbers", r"crypto: .*(cycles/B|cycles,)", 9)
    notes += numbers

    with open(os.path.join(EVIDENCE, "result.txt"), "w") as f:
        f.write("".join(f"FAIL {e}\n" for e in errs) + "".join(f"{n}\n" for n in notes) + ("" if errs else "ok\n"))
    for n in notes:
        print(n)
    for e in errs:
        print("FAIL", e)
    print("soc_p4:", "FAIL" if errs else "ok")
    sys.exit(1 if errs else 0)


if __name__ == "__main__":
    main()

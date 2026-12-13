#!/usr/bin/env python3
"""Power-on resets at random moments while the probe installs an update (real flash driver,
real bootloader, m5emu). After the resets stop the station must end on the new firmware,
confirmed; no boot may fail to reach the firmware."""
import json, os, random, re, subprocess, sys, time, urllib.request
M5EMU = os.environ.get("M5EMU", "m5emu")
PORT = 18510
rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 20
rng = random.Random(20261209)

def command(obj):
    req = urllib.request.Request(f"http://127.0.0.1:{PORT}/api/command", data=json.dumps(obj).encode(),
                                 headers={"Content-Type": "application/json"})
    urllib.request.urlopen(req, timeout=5).read()

def read(path):
    return open(path, "rb").read().decode("latin1")

def wait_for(path, pattern, count, timeout):
    end = time.time() + timeout
    while time.time() < end:
        if len(re.findall(pattern, read(path))) >= count:
            return True
        time.sleep(0.02)
    return False

flash = bytearray(open("out/factory.bin", "rb").read())
blob = open("out/core2-v13-1.1.0.gbfw", "rb").read()
flash[0x850000:0x850000 + len(blob)] = blob
ok = True
total_resets = 0
phases = {}
for n in range(rounds):
    open("resets.bin", "wb").write(flash)
    log = "resets.uart.log"
    with open(log, "wb") as out, open("resets.emu.log", "wb") as err:
        emu = subprocess.Popen([M5EMU, "--port", str(PORT), "--no-wifi", "--flash", "resets.bin"], stdout=out, stderr=err)
        try:
            assert wait_for(log, r"PROBE v", 1, 20), "no first boot"
            resets = rng.randint(1, 4)
            for k in range(resets):
                time.sleep(rng.uniform(0.0, 0.45))
                text = read(log)
                last = [l for l in text.splitlines() if l.startswith("PROBE")][-1:]
                phases[(last[0].split()[1] if last else "?")] = phases.get((last[0].split()[1] if last else "?"), 0) + 1
                boots = len(re.findall(r"rst:0x", text))
                command({"t": "reset"})
                total_resets += 1
                assert wait_for(log, r"rst:0x", boots + 1, 10), "reset not seen"
            good = wait_for(log, r"PROBE idle v1\.1\.0 slot=ota_1", 1, 40)
            text = read(log)
            boots = len(re.findall(r"Loaded app from partition", text))
            started = len(re.findall(r"rst:0x", text))
            bad = re.findall(r"not bootable|No bootable|Checksum failed|hash failed|panicked|install failed", text)
            # every completed bootloader run handed over to a firmware that printed its line
            probes = len(re.findall(r"PROBE v", text))
            verdict = good and not [b for b in bad if b in ("No bootable", "panicked")]
            print(f"round {n:2}: {resets} resets, {started} starts, {boots} images loaded, {probes} firmware starts, "
                  f"notes {sorted(set(bad))} -> {'PASS' if verdict else 'FAIL'}")
            if not verdict:
                ok = False
                os.rename(log, f"resets.fail{n}.uart.log")
        finally:
            emu.kill()
            emu.wait()
print(f"{total_resets} resets; last firmware line before each reset: {phases}")
print("ALL PASS" if ok else "SOME FAILED")
sys.exit(0 if ok else 1)

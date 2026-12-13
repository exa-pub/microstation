#!/usr/bin/env python3
"""Whole update chains on the real bootloader in m5emu: the probe firmware installs packages
from a staging area of the flash with the real fwupdate crate and the real flash driver."""
import os, re, subprocess, sys
M5EMU = os.environ.get("M5EMU", "m5emu")

def run(name, packages, seconds, expect):
    flash = bytearray(open("out/factory.bin", "rb").read())
    for i, p in enumerate(packages):
        blob = open("out/" + p, "rb").read()
        flash[0x850000 + i * 0x100000:0x850000 + i * 0x100000 + len(blob)] = blob
    open(f"{name}.bin", "wb").write(flash)
    with open(f"{name}.uart.log", "wb") as out, open(f"{name}.emu.log", "wb") as err:
        subprocess.run([M5EMU, "--no-web", "--fast", "--no-wifi", "--seconds", str(seconds), "--flash", f"{name}.bin"],
                       stdout=out, stderr=err, timeout=600, check=True)
    text = open(f"{name}.uart.log", "rb").read().decode("latin1")
    events = []
    for line in text.splitlines():
        m = re.search(r"Loaded app from partition at offset (0x[0-9a-f]+)", line)
        if m:
            events.append("boot " + {"0x20000": "ota_0", "0x420000": "ota_1"}[m.group(1)])
        m = re.match(r"PROBE (v\S+) \((\w+)\) slot=(\S+) paddr=\S+ report=(.*)", line)
        if m:
            rep = m.group(4)
            rep = re.sub(r"Trial \{ attempt: (\d), of: (\d).*", r"Trial \1/\2", rep)
            rep = re.sub(r"Normal \{ rolled_back: None \}", "Normal", rep)
            rep = re.sub(r"Normal \{ rolled_back: Some\(Rollback \{ version: (\S+), reason: (\w+) \}\) \}", r"Normal, rolled back \1 \2", rep)
            rep = re.sub(r"RollBackNow.*", "RollBackNow", rep)
            events.append(f"{m.group(1)} {m.group(3)} {rep}")
        for key in ("PROBE installing", "PROBE confirmed", "PROBE idle", "PROBE install failed"):
            if key in line:
                events.append(line[line.index(key):].strip())
        m = re.search(r"esp_image: (Checksum failed|Image hash failed)|boot: (OTA app partition slot \d is not bootable)", line)
        if m:
            events.append("bootloader: " + (m.group(1) or m.group(2)))
    ok = events == expect
    print(f"== {name}: {'PASS' if ok else 'FAIL'}")
    for i in range(max(len(events), len(expect))):
        g = events[i] if i < len(events) else "-"
        e = expect[i] if i < len(expect) else "-"
        print(f"   {'  ' if g == e else '!!'} {g}" + ("" if g == e else f"      (expected: {e})"))
    return ok

ok = True
ok &= run("chain_update_crash_rollback", ["core2-v13-1.1.0.gbfw", "core2-v13-1.2.0.gbfw"], 40, [
    "boot ota_0", "v1.0.0 ota_0 Normal", "PROBE installing v1.2.0",
    "boot ota_1", "v1.2.0 ota_1 Trial 1/3",
    "boot ota_1", "v1.2.0 ota_1 Trial 2/3",
    "boot ota_1", "v1.2.0 ota_1 Trial 3/3",
    "boot ota_1", "v1.2.0 ota_1 RollBackNow",
    "boot ota_0", "v1.0.0 ota_0 Normal, rolled back v1.2.0 TriesExhausted", "PROBE installing v1.1.0",
    "boot ota_1", "v1.1.0 ota_1 Trial 1/3", "PROBE confirmed v1.1.0", "PROBE idle v1.1.0 slot=ota_1",
])
ok &= run("chain_no_network_reject", ["core2-v13-1.3.0.gbfw"], 20, [
    "boot ota_0", "v1.0.0 ota_0 Normal", "PROBE installing v1.3.0",
    "boot ota_1", "v1.3.0 ota_1 Trial 1/3",
    "boot ota_0", "v1.0.0 ota_0 Normal, rolled back v1.3.0 Unhealthy", "PROBE idle v1.0.0 slot=ota_0",
])
ok &= run("chain_image_refused_by_bootloader", ["core2-v13-1.4.0-broken.gbfw"], 20, [
    "boot ota_0", "v1.0.0 ota_0 Normal", "PROBE installing v1.4.0",
    "bootloader: Checksum failed", "bootloader: OTA app partition slot 1 is not bootable",
    "boot ota_0", "v1.0.0 ota_0 Normal, rolled back v1.4.0 NotBootable", "PROBE idle v1.0.0 slot=ota_0",
])
ok &= run("chain_two_good_updates", ["core2-v13-1.1.0.gbfw", "core2-v13-1.4.0.gbfw"], 30, [
    "boot ota_0", "v1.0.0 ota_0 Normal", "PROBE installing v1.4.0",
    "boot ota_1", "v1.4.0 ota_1 Trial 1/3", "PROBE confirmed v1.4.0", "PROBE idle v1.4.0 slot=ota_1",
])
print("ALL PASS" if ok else "SOME FAILED")
sys.exit(0 if ok else 1)

#!/usr/bin/env python3
"""Boot every scenario image in m5emu and compare the real bootloader (+ probe firmware) with
the model's prediction (expected.txt written by the crate's `flashimg` example)."""
import os, re, shutil, subprocess, sys
M5EMU = os.environ.get("M5EMU", "m5emu")
d = sys.argv[1]
ok = True
rows = []
for line in open(os.path.join(d, "expected.txt")):
    name, slots, e0, e1 = line.split()
    work = os.path.join(d, "work.bin")
    shutil.copy(os.path.join(d, name + ".bin"), work)
    log = os.path.join(d, name + ".uart.log")
    with open(log, "wb") as out, open(os.path.join(d, name + ".emu.log"), "wb") as err:
        subprocess.run([M5EMU, "--no-web", "--fast", "--no-wifi", "--seconds", "20", "--flash", work],
                       stdout=out, stderr=err, timeout=300, check=True)
    text = open(log, "rb").read().decode("latin1")
    offs = re.findall(r"Loaded app from partition at offset (0x[0-9a-f]+)", text)
    got_slots = ",".join({"0x20000": "0", "0x420000": "1"}[o] for o in offs)
    flash = open(work, "rb").read()
    g0, g1 = flash[0xF000:0xF020].hex(), flash[0x10000:0x10020].hex()
    idle = "PROBE idle" in text
    wrote = "Set actual ota_seq" in text
    good = got_slots == slots and g0 == e0 and g1 == e1 and idle
    ok &= good
    rows.append((name, slots, got_slots, "yes" if wrote else "no", "PASS" if good else "FAIL"))
    if not good:
        print(f"FAIL {name}: slots model {slots} real {got_slots}; idle={idle}\n  e0 model {e0}\n  e0 real  {g0}\n  e1 model {e1}\n  e1 real  {g1}")
os.remove(os.path.join(d, "work.bin"))
print(f"{'scenario':34} {'model':6} {'real':6} {'bl wrote otadata':17} result")
for r in rows:
    print(f"{r[0]:34} {r[1]:6} {r[2]:6} {r[3]:17} {r[4]}")
print("ALL PASS" if ok else "SOME FAILED")
sys.exit(0 if ok else 1)

#!/usr/bin/env python3
"""axp.py LOG: decode the last `axp` dump of the bring-up console (AXP192 registers 0x00..0xBF)."""
import re, sys

r, cur = None, []
for line in open(sys.argv[1], "rb").read().decode("latin1").splitlines():
    line = re.sub(r"\x1b\[[0-9;]*m", "", line).strip()
    if line.startswith("#A end"):
        r, cur = bytes.fromhex("".join(cur)), []
    elif line.startswith("#A "):
        cur.append(line[3:])
if r is None:
    sys.exit("no axp dump")
adc12 = lambda a: r[a] << 4 | r[a + 1] & 0x0F
adc13 = lambda a: r[a] << 5 | r[a + 1] & 0x1F
bit = lambda v, n: (v >> n) & 1
s0, s1 = r[0x00], r[0x01]
print(f"0x00 power status {s0:#04x}: ACIN present {bit(s0,7)} usable {bit(s0,6)}, VBUS present {bit(s0,5)} usable {bit(s0,4)}, "
      f"battery current direction {'charging' if bit(s0,2) else 'discharging'}")
print(f"0x01 charge status {s1:#04x}: over-temperature {bit(s1,7)}, charging {bit(s1,6)}, battery connected {bit(s1,5)}")
print(f"0x03 chip id {r[0x03]:#04x} (AXP192 = 0x03)")
o = r[0x12]
print(f"0x12 outputs {o:#04x}: DCDC1 {bit(o,0)} DCDC3 {bit(o,1)} LDO2 {bit(o,2)} LDO3(motor) {bit(o,3)} DCDC2 {bit(o,4)} EXTEN(5V boost) {bit(o,6)}")
print(f"0x26 DCDC1 {700 + 25 * (r[0x26] & 0x7F)} mV (ESP32), 0x27 DCDC3 {700 + 25 * (r[0x27] & 0x7F)} mV (backlight), "
      f"0x28 LDO2 {1800 + 100 * (r[0x28] >> 4)} mV (LCD, SD), LDO3 {1800 + 100 * (r[0x28] & 15)} mV (motor)")
print(f"0x30 VBUS-IPSOUT {r[0x30]:#04x}, 0x31 VOFF {r[0x31]:#04x}, 0x33 charge control {r[0x33]:#04x}, 0x35 backup battery {r[0x35]:#04x}, 0x36 PEK {r[0x36]:#04x}, 0x82 ADC enable {r[0x82]:#04x}")
print(f"GPIO: 0x90 GPIO0 {r[0x90]:#04x}, 0x92 GPIO1 {r[0x92]:#04x}, 0x93 GPIO2 {r[0x93]:#04x}, 0x94 state {r[0x94]:#04x} (bit 2 = SPK_EN), "
      f"0x95 GPIO3/4 {r[0x95]:#04x}, 0x96 state {r[0x96]:#04x} (bit 1 = LCD/touch reset released)")
print(f"ACIN {adc12(0x56) * 1.7:.0f} mV {adc12(0x58) * 0.625:.0f} mA; VBUS {adc12(0x5A) * 1.7:.0f} mV {adc12(0x5C) * 0.375:.0f} mA; "
      f"chip temperature {adc12(0x5E) * 0.1 - 144.7:.1f} C")
print(f"battery {adc12(0x78) * 1.1:.0f} mV, charge {adc13(0x7A) * 0.5:.0f} mA, discharge {adc13(0x7C) * 0.5:.0f} mA; APS (system) {adc12(0x7E) * 1.4:.0f} mV")

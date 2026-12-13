#!/usr/bin/env python3
"""Turn the `PROF` lines of a station log (console commands `prof`, `prof dump` of a firmware
built with `--features prof`) into a profile: samples per function and per crate.

    python3 prof.py ELF LOG [LOG...] [--top N] [--core 0|1] [--idle-out]

The ELF must be the one the image was built from. A sample is the address a core was at when
its timer fired (every 997 µs); the idle loop (`waiti`) is listed like everything else unless
--idle-out is given, in which case percentages are of the non-idle samples.
"""
import bisect, collections, re, subprocess, sys


def symbols(elf):
    """-> sorted [(start, size, name)] of the functions (demangled)."""
    out = subprocess.run(["xtensa-esp32-elf-nm", "-S", "-n", "-C", elf], capture_output=True, text=True, check=True).stdout
    syms = []
    for line in out.splitlines():
        m = re.match(r"([0-9a-f]{8}) ([0-9a-f]{8}) [tTwW] (.*)$", line)
        if m: syms.append((int(m.group(1), 16), int(m.group(2), 16), m.group(3)))
    return syms


def crate_of(name):
    """A rough owner: the first path segment of the demangled name (generic code is named after
    the crate that defines it; `<T as Trait>::f` after the type's crate)."""
    n = name
    while n.startswith("<") or n.startswith("&") or n.startswith("("):
        n = n[1:]
    n = re.sub(r"^(impl|dyn|mut|const) ", "", n)
    m = re.match(r"([A-Za-z_][A-Za-z0-9_]*)::", n)
    if m: return m.group(1)
    return "(C / asm)"


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    opts = sys.argv[1:]
    top = int(opts[opts.index("--top") + 1]) if "--top" in opts else 40
    only = int(opts[opts.index("--core") + 1]) if "--core" in opts else None
    args = [a for a in args if not a.isdigit()]
    elf, logs = args[0], args[1:]
    syms = symbols(elf)
    starts = [s[0] for s in syms]
    samples = {0: [], 1: []}
    for path in logs:
        with open(path, "rb") as f: text = f.read().decode(errors="replace")
        text = re.sub(r"\x1b\[[0-9;]*m", "", text)
        for core, rest in re.findall(r"PROF ([01])((?: [0-9a-f]{8})+)", text):
            samples[int(core)] += [int(x, 16) for x in rest.split()]

    def name_of(pc):
        i = bisect.bisect_right(starts, pc) - 1
        if i >= 0 and pc < syms[i][0] + max(syms[i][1], 1): return syms[i][2]
        if i >= 0 and pc - syms[i][0] < 0x400: return syms[i][2] + " (+)"
        return f"? {pc >> 16:04x}xxxx"

    for core in (0, 1):
        if only is not None and core != only: continue
        pcs = samples[core]
        if not pcs: continue
        names = [name_of(pc) for pc in pcs]
        idle = sum(1 for n in names if "waiti" in n or "wait_for_interrupt" in n or "idle" in n.lower())
        busy = [n for n in names if not ("waiti" in n or "wait_for_interrupt" in n or "idle" in n.lower())] if "--idle-out" in opts else names
        total = len(busy)
        print(f"== core {core}: {len(pcs)} samples, {idle} idle ({100 * idle / len(pcs):.1f} %)" + (f"; percentages of the {total} busy ones" if "--idle-out" in opts else ""))
        by_fn = collections.Counter(busy)
        by_crate = collections.Counter(crate_of(n) for n in busy)
        print("-- by crate")
        for c, n in by_crate.most_common(25):
            print(f"{100 * n / total:6.2f} %  {n:6}  {c}")
        print("-- by function")
        for f, n in by_fn.most_common(top):
            print(f"{100 * n / total:6.2f} %  {n:6}  {f[:150]}")


if __name__ == "__main__":
    main()

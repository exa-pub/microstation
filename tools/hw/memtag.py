#!/usr/bin/env python3
"""memtag.py ELF LOG [FROM_BYTE] [--by fn|cat] [--top N]: the heap blocks of a `memtag dump`
(bring-up image built with STATION_MEMTAG=1) by owner.

The owner of a block is the first function of its backtrace that is not allocator plumbing
(the router, `__rust_alloc`, RawVec, Box::new, Vec growth, ...). Output: one line per owner
and region (internal RAM, PSRAM lower half = PRO CPU's cache, upper half = APP CPU's), bytes
and blocks, largest first. The dump is the last one in LOG after FROM_BYTE.
"""
import re, subprocess, sys
from collections import defaultdict

args = [a for a in sys.argv[1:] if not a.startswith("--")]
opts = sys.argv[1:]
elf, log = args[0], args[1]
start = int(args[2]) if len(args) > 2 else 0
top = int(opts[opts.index("--top") + 1]) if "--top" in opts else 60
with open(log, "rb") as f:
    f.seek(start)
    data = f.read().decode("latin1")
# the last complete dump
dumps = data.split("#T head")
if len(dumps) < 2:
    sys.exit("no dump")
dump = "#T head" + dumps[-1]
head = dump.splitlines()[0]
blocks = []
for line in dump.splitlines()[1:]:
    m = re.match(r"#T ([0-9a-f]{8}) (\d+) (\d)((?: [0-9a-f]{8})*)", line.strip())
    if m:
        blocks.append((int(m[1], 16), int(m[2]), int(m[3]), [int(x, 16) for x in m[4].split()]))
    if line.startswith("#T end"):
        break
pcs = sorted({p for b in blocks for p in b[3]})
out = subprocess.run(["xtensa-esp32-elf-addr2line", "-f", "-C", "-e", elf] + ["%x" % p for p in pcs],
                     capture_output=True, text=True).stdout.splitlines()
name = {p: out[2 * i] for i, p in enumerate(pcs)}
PLUMB = re.compile(r"^(station_fw::mem::|<station_fw::mem::|esp_alloc::|<esp_alloc::|_esp_alloc|__rustc::|__rust_|alloc::|<alloc::|core::|<core::|"
                   r"malloc|calloc|realloc|free|<allocator_api2|allocator_api2|hashbrown|<hashbrown|"
                   r"<heapless|esp_radio::compat::malloc|<\[.*\]>::to_vec|<T as alloc|"
                   r"<embassy_executor::raw::TaskStorage)")

def short(fn):
    # drop generic arguments: keep the path
    out, depth = "", 0
    for ch in fn:
        if ch == "<":
            depth += 1
            if depth == 1 and out.endswith("::"):
                out = out[:-2]
            continue
        if ch == ">":
            depth -= 1
            continue
        if depth <= (1 if fn.startswith("<") else 0):
            out += ch
    return out.strip()[:100]

def inner(fn, prefix):
    # the first path inside `prefix<...`: Box<station::cloud::run<...>> -> station::cloud::run
    rest = fn[len(prefix):]
    m = re.match(r"[A-Za-z0-9_:]+", rest.lstrip("<"))
    return m[0] if m else rest[:60]

def owner(b):
    fns = [name.get(p, "?") for p in b[3]]
    for fn in fns:
        # a boxed future or value: the type says more than the caller
        if fn.startswith("<alloc::boxed::Box<"):
            return "Box<" + inner(fn, "<alloc::boxed::Box<") + ">"
        if fn.startswith("<alloc::rc::Rc<") or fn.startswith("<alloc::sync::Arc<"):
            return "Rc/Arc<" + inner(fn, fn.split("<", 2)[0] + "<" + fn.split("<", 2)[1] + "<") + ">"
        if fn.startswith("<embassy_executor::raw::TaskStorage<"):
            return "task " + inner(fn, "<embassy_executor::raw::TaskStorage<")
        if fn.startswith("<embassy_executor::raw::SyncExecutor>::poll"):
            return "a task's own body (inlined into the executor)"
        if not PLUMB.match(fn):
            return short(fn)
    return short(fns[-1]) if fns else "?"

ext = 0x3F800000
def region(p):
    if not (ext <= p < ext + 0x400000):
        return "internal"
    return "psram-lo" if p < ext + 0x200000 else "psram-hi"

tot = defaultdict(lambda: [0, 0])
by = defaultdict(lambda: [0, 0])
for b in blocks:
    r = region(b[0])
    tot[(r, b[2])][0] += b[1]; tot[(r, b[2])][1] += 1
    k = (r, b[2], owner(b))
    by[k][0] += b[1]; by[k][1] += 1
print(head)
for (r, c), (s, n) in sorted(tot.items()):
    print("TOTAL %-9s core%d %8d B %5d blocks" % (r, c, s, n))
for (r, c, o), (s, n) in sorted(by.items(), key=lambda kv: -kv[1][0])[:top]:
    print("%-9s core%d %8d B %5d  %s" % (r, c, s, n, o))

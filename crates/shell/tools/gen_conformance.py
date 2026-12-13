#!/usr/bin/env python3
"""Generate tests/conformance/expected.json by running every case of
tests/conformance/cases_*.txt in the real bash on this machine.

Each case runs in a fresh temporary sandbox prepared by fixture.sh, with
cwd = <sandbox>/w and HOME = <sandbox>/home. The sandbox prefix is removed
from the recorded output, so in the emulated shell the same case runs with
cwd /w and HOME /home.

Usage: python3 tools/gen_conformance.py   (from the crate directory)
"""
import glob
import json
import os
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
CONF = os.path.join(HERE, "..", "tests", "conformance")
SHELL = os.environ.get("CONFORMANCE_SHELL", "bash")


def parse_cases(path):
    cases = []
    name, flags, lines = None, [], []
    for line in open(path, encoding="utf-8").read().split("\n"):
        if line.startswith("### "):
            if name is not None:
                cases.append((name, flags, "\n".join(lines).rstrip("\n")))
            parts = line[4:].split()
            name, flags, lines = parts[0], parts[1:], []
        elif name is not None:
            lines.append(line)
    if name is not None:
        cases.append((name, flags, "\n".join(lines).rstrip("\n")))
    return cases


def run_case(script, fixture):
    root = tempfile.mkdtemp(prefix="sfsconf")
    try:
        env = {
            "PATH": "/usr/bin:/bin",
            "HOME": os.path.join(root, "home"),
            "LC_ALL": "C",
            "TZ": "UTC",
        }
        subprocess.run([SHELL, "-c", fixture], cwd=root, env=env, check=True)
        work = os.path.join(root, "w")
        p = subprocess.run(
            [SHELL, "-c", script],
            cwd=work,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=20,
        )
        fix = lambda b: b.decode("utf-8", "replace").replace(root, "")
        return fix(p.stdout), fix(p.stderr), p.returncode
    finally:
        shutil.rmtree(root, ignore_errors=True)


def main():
    fixture = open(os.path.join(CONF, "fixture.sh"), encoding="utf-8").read()
    out = []
    seen = set()
    for path in sorted(glob.glob(os.path.join(CONF, "cases_*.txt"))):
        group = os.path.basename(path)[len("cases_"):-len(".txt")]
        for name, flags, script in parse_cases(path):
            if name in seen:
                sys.exit(f"duplicate case name: {name}")
            seen.add(name)
            try:
                stdout, stderr, code = run_case(script, fixture)
            except subprocess.TimeoutExpired:
                sys.exit(f"case {name} timed out in {SHELL}")
            stderr_mode = "exact" if "!stderr" in flags else "ignore" if "~stderr" in flags else "empty"
            out.append(
                {
                    "group": group,
                    "name": name,
                    "script": script,
                    "stdout": stdout,
                    "stderr": stderr,
                    "code": code,
                    "stderr_mode": stderr_mode,
                }
            )
    dest = os.path.join(CONF, "expected.json")
    with open(dest, "w", encoding="utf-8") as f:
        json.dump({"shell": SHELL, "cases": out}, f, indent=1, ensure_ascii=False)
        f.write("\n")
    print(f"{len(out)} cases written to {os.path.normpath(dest)}")


if __name__ == "__main__":
    main()

"""Driver for tools/fakegrok, the fake backend of the cloud tests: one server process per test
(state does not leak between tests), its `ctl` command line for what a person would type, and
its control API (HTTP + JSON) where a test needs the whole record of a request. Standard
library only.

The backend URL is compiled into the firmware image, so every cloud test uses the same three
ports (HTTPS, HTTP, control): the tests run one after another.
"""
import base64, json, os, socket, subprocess, time, urllib.error, urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
FAKEGROK = os.environ.get("FAKEGROK", os.path.join(ROOT, ".target/host/release/fakegrok"))
STATE_DIR = os.environ.get("FAKEGROK_STATE_DIR", os.path.join(ROOT, "tests/.fakegrok"))
HOST_ADDR = os.environ.get("STATION_TEST_HOST", "172.17.0.1")
PORT = int(os.environ.get("FAKEGROK_PORT", "18160"))       # HTTPS; HTTP is +1, the control API +2


class FakeError(AssertionError):
    pass


class FakeGrok:
    def __init__(self, log_dir, settings=(), port=PORT, strict=True, http_port=None):
        """Start the fake. `settings`: `key=value` configuration overrides. `strict`: header
        profiles and the checksum time bucket are enforced, not only recorded. `http_port`:
        another plain-HTTP port than port + 1 (a test that serves the station's time itself)."""
        self.https, self.http, self.control_port = port, http_port or port + 1, port + 2
        self.control = f"http://127.0.0.1:{self.control_port}"
        self.api_base = f"https://{HOST_ADDR}:{self.https}"
        self.dir = log_dir
        # True: every request is sent as "approved by the user" (the station's Bot access is
        # "ask" by default and the fake's server decides: without it a request is refused)
        self.approved = False
        for p in (self.https, self.http, self.control_port):
            s = socket.socket()
            try:
                s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                s.bind(("0.0.0.0", p))
            except OSError:
                raise FakeError(f"port {p} is in use: another fakegrok (or cloud test run) is active; "
                                f"the cloud tests cannot share the backend ports {port}-{port + 2}") from None
            finally:
                s.close()
        sets = list(settings) + (["strict_headers=true", "checksum=strict"] if strict else [])
        cmd = [FAKEGROK, "serve", "--bind", "0.0.0.0", "--public-host", HOST_ADDR, "--https-port", str(self.https),
               "--http-port", str(self.http), "--control-port", str(self.control_port), "--state-dir", STATE_DIR, "-v"]
        for s in sets: cmd += ["--set", s]
        # (`wide`: every cipher suite, as the realtime voice host has ChaCha20-Poly1305; the
        # default `production` is what the API host accepts)
        if os.environ.get("FAKEGROK_TLS_PROFILE"):
            cmd += ["--tls-profile", os.environ["FAKEGROK_TLS_PROFILE"]]
        self.log_path = os.path.join(log_dir, "fakegrok.log")
        self.log_file = open(self.log_path, "wb")
        self.proc = subprocess.Popen(cmd, stdout=self.log_file, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL)
        end = time.time() + 20
        while True:
            if self.proc.poll() is not None:
                raise FakeError(f"fakegrok exited at start: {open(self.log_path).read()[-600:]}")
            try:
                self.get("info")
                break
            except (OSError, FakeError):
                if time.time() > end:
                    self.close()
                    raise FakeError("fakegrok did not start listening") from None
                time.sleep(0.05)

    def close(self):
        """Keep the request log and the violations as evidence, then stop the process (only ours)."""
        if self.proc.poll() is None:
            try:
                with open(os.path.join(self.dir, "fakegrok_requests.txt"), "w") as f:
                    for r in self.get("log?limit=100000&headers=0"):
                        f.write(f"{r.get('id')} {r.get('listener')} {r.get('method')} {r.get('path')} -> {r.get('status')} "
                                f"{r.get('code') or ''} {r.get('note') or ''}\n")
                with open(os.path.join(self.dir, "fakegrok_violations.json"), "w") as f:
                    json.dump(self.get("violations"), f, indent=1)
            except Exception:
                pass
            self.proc.terminate()
            try: self.proc.wait(5)
            except subprocess.TimeoutExpired: self.proc.kill()
        self.log_file.close()

    def __enter__(self): return self
    def __exit__(self, *a): self.close()

    # ---------------------------------------------------------------- control API
    def _call(self, method, path, body=None, timeout=30, raw=False):
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(f"{self.control}/control/{path.lstrip('/')}", data=data, method=method,
                                     headers={"Content-Type": "application/json"})
        try:
            out = urllib.request.urlopen(req, timeout=timeout).read()
        except urllib.error.HTTPError as e:
            raise FakeError(f"fakegrok control {method} {path}: {e.code} {e.read()[:300]!r}") from None
        return out if raw else json.loads(out or b"null")

    def get(self, path, **kw): return self._call("GET", path, **kw)
    def post(self, path, body=None, **kw): return self._call("POST", path, body if body is not None else {}, **kw)

    # ---------------------------------------------------------------- the command line
    def ctl(self, *args, timeout=120, check=False):
        """`fakegrok ctl ARGS…` against this server -> CompletedProcess (text)."""
        p = subprocess.run([FAKEGROK, "ctl", "--control", self.control, *[str(a) for a in args]],
                           capture_output=True, text=True, timeout=timeout)
        if check and p.returncode != 0:
            raise FakeError(f"fakegrok ctl {' '.join(str(a) for a in args)}: exit {p.returncode}: {(p.stdout + p.stderr)[-600:]}")
        return p

    def exec(self, command, approve=None, wait=120):
        """`ctl exec [--approve] -- COMMAND` -> (exit status, stdout, stderr). 125 = refused / no exit."""
        if approve is None: approve = self.approved
        args = ["exec", "--wait-ms", int(wait * 1000)] + (["--approve"] if approve else []) + ["--", command]
        p = self.ctl(*args, timeout=wait + 30)
        return p.returncode, p.stdout, p.stderr

    def ok(self, command, wait=120):
        """Run a command that must succeed; returns its stdout."""
        code, out, err = self.exec(command, wait=wait)
        if code != 0: raise FakeError(f"`{command}` on the station: exit {code}\nstdout: {out[-600:]}\nstderr: {err[-600:]}")
        return out

    def approve(self, code, wait=60):
        return self.ctl("approve", code, "--wait-ms", int(wait * 1000), timeout=wait + 30, check=True)

    def wait_online(self, wait=120):
        """-> the machine id of the registered computer once its Watch stream is up."""
        p = self.ctl("wait-online", "--timeout-ms", int(wait * 1000), timeout=wait + 30)
        mid = p.stdout.strip()
        if p.returncode != 0 or not mid: raise FakeError(f"no computer came online within {wait} s: {p.stderr.strip()}")
        if not self.computer().get("online"): raise FakeError(f"the computer is registered but not online after {wait} s")
        return mid

    def computer(self): return self.get("computers/first")

    def violations(self): return self.get("violations")

    def assert_clean(self):
        """`ctl violations --fail`: the station broke no rule of the protocol."""
        p = self.ctl("violations", "--fail")
        if p.returncode != 0:
            raise FakeError(f"protocol violations recorded by fakegrok:\n{(p.stdout + p.stderr)[-1500:]}")

    # ---------------------------------------------------------------- requests with their record
    def enqueue(self, spec):
        if self.approved and spec.get("kind") != "cancel": spec = {"authorized_by_approval": True, **spec}
        return self.post("computers/first/requests", spec)["request_id"]

    def result(self, request_id, wait=120, events=False):
        """The record of a request once it is done (waits up to `wait` s of wall time)."""
        end = time.time() + wait
        while True:
            r = self.get(f"requests/{request_id}?wait_ms=5000&events={1 if events else 0}", timeout=30)
            if r.get("state") == "done": return r
            if time.time() > end: raise FakeError(f"request {request_id} not done after {wait} s: state {r.get('state')}")

    def request(self, spec, wait=120, events=False):
        return self.result(self.enqueue(spec), wait, events)

    def sh(self, command, wait=120, **flags):
        """A shell request's whole record (stdout, stderr, exit_code, error, outcome, …)."""
        return self.request({"kind": "shell", "command": command, **flags}, wait)

    def read(self, path, wait=120):
        """A Read request -> the file's text (None if the station refused or failed it)."""
        r = self.request({"kind": "read", "path": path}, wait)
        return (((r.get("result") or {}).get("readResult") or {}).get("success") or {}).get("content")

    def upload(self, path, data, wait=600):
        return self.request({"kind": "upload", "path": path, "data_b64": base64.b64encode(data).decode()}, wait)

    def download(self, path, wait=600):
        """-> (record, bytes)."""
        r = self.request({"kind": "download", "path": path}, wait)
        if r.get("error"): return r, b""
        return r, self.get(f"requests/{r['request_id']}/file", raw=True, timeout=60)

    def skills(self, agent_id=None):
        return self.get("skills" + (f"?agent_id={urllib.parse.quote(agent_id)}" if agent_id else ""))

    def log(self, path=""):
        return self.get(f"log?limit=100000&headers=0&path={urllib.parse.quote(path)}")

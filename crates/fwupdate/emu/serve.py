#!/usr/bin/env python3
"""A static file server for update tests: GET with `Range: bytes=N-`, and faults on request.

    serve.py DIR [--port 18520] [--bind 0.0.0.0] [--drop-after BYTES] [--no-range] [--redirects]
             [--log FILE]

--drop-after N   close every connection after N body bytes (the station must resume)
--no-range       ignore Range headers (the station must skip what it has)
--redirects      answer as GitHub Releases do: /PATH is a 302 to /download/PATH, which is a 302
                 to a signed URL of about 1 KB, /assets/PATH?...&sig=..., which serves the file
Each request is logged as `GET /path from=N status=S sent=B`, to stdout or --log.
"""
import argparse
import http.server
import os
import sys

parser = argparse.ArgumentParser()
parser.add_argument("dir")
parser.add_argument("--port", type=int, default=18520)
parser.add_argument("--bind", default="0.0.0.0")
parser.add_argument("--drop-after", type=int, default=0)
parser.add_argument("--no-range", action="store_true")
parser.add_argument("--redirects", action="store_true")
parser.add_argument("--log")
args = parser.parse_args()
root = os.path.realpath(args.dir)
log = open(args.log, "a") if args.log else sys.stdout


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def redirect(self):
        """With --redirects: the hop this request is, or None when it asks for the file."""
        if self.path.startswith("/assets/"):
            return None
        if self.path.startswith("/download/"):
            sig = os.urandom(8).hex() * 59
            return (f"http://{self.headers.get('Host')}/assets{self.path[len('/download'):]}"
                    f"?sp=r&se=2099-01-01T00%3A00%3A00Z&sig={sig}")
        return "/download" + self.path

    def do_GET(self):
        file = self.path
        if args.redirects:
            location = self.redirect()
            if location:
                self.send_response(302)
                self.send_header("Location", location)
                self.send_header("Content-Length", "0")
                self.send_header("Connection", "close")
                self.end_headers()
                print(f"GET {self.path} status=302", file=log, flush=True)
                self.close_connection = True
                return
            file = self.path[len("/assets"):]
        path = os.path.realpath(os.path.join(root, file.split("?")[0].lstrip("/")))
        if not path.startswith(root + os.sep) or not os.path.isfile(path):
            self.send_error(404)
            print(f"GET {self.path} status=404", file=log, flush=True)
            return
        data = open(path, "rb").read()
        start = 0
        rng = self.headers.get("Range", "")
        if rng.startswith("bytes=") and not args.no_range:
            start = int(rng[6:].split("-")[0] or 0)
            if start >= len(data):
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{len(data)}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                print(f"GET {self.path} from={start} status=416", file=log, flush=True)
                return
        body = data[start:]
        self.send_response(206 if start else 200)
        if start:
            self.send_header("Content-Range", f"bytes {start}-{len(data) - 1}/{len(data)}")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Connection", "close")
        self.end_headers()
        sent = body if not args.drop_after else body[: args.drop_after]
        try:
            self.wfile.write(sent)
        except OSError:
            pass
        print(f"GET {self.path} from={start} status={206 if start else 200} sent={len(sent)}",
              file=log, flush=True)
        self.close_connection = True


http.server.ThreadingHTTPServer((args.bind, args.port), Handler).serve_forever()

#!/usr/bin/env python3
"""A stand-in gateway version for scripts/upgrade_rehearsal.py.

It answers the few routes and flags an upgrade uses and streams fake chat
answers, so a rehearsal needs no provider. STAND_IN_FAULT, set in the image,
makes a bad version:
  never_healthy   /health answers 500
  schema          data opened by this version cannot be opened by another
  crash           exits in the middle of its third chat answer
  errors          chat answers fail with HTTP 500
"""
import fcntl
import http.server
import json
import os
import pathlib
import signal
import sys
import threading
import time
import urllib.error
import urllib.request

VERSION = os.environ["STAND_IN_VERSION"]
FAULT = os.environ.get("STAND_IN_FAULT", "")
DATA = pathlib.Path("/app/data")
chats = 0
counter = threading.Lock()


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def answer(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/health":
            self.answer(500 if FAULT == "never_healthy" else 200, {
                "status": "ok", "build": {"source_sha": VERSION},
                "provider_leases": {"enabled": True, "held": []},
            })
        else:
            self.answer(200, {"data": [], "version": VERSION})

    def do_POST(self):
        global chats
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        with counter:
            chats += 1
            number = chats
        if FAULT == "errors":
            self.answer(500, {"error": {"code": "internal"}})
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        # One short write per 50 ms, for as long as the client asked.
        pieces = max(1, int(request["seconds"] * 20))
        for index in range(pieces + 1):
            text = f"data: {VERSION[:7]} {index}\n\n" if index < pieces else "data: [DONE]\n\n"
            self.wfile.write(f"{len(text):x}\r\n{text}\r\n".encode())
            if FAULT == "crash" and number == 3:
                os._exit(1)
            time.sleep(0.05)
        self.wfile.write(b"0\r\n\r\n")


def serve():
    # One writer format per data directory, like a database schema version.
    schema = "2" if FAULT == "schema" else "1"
    with open(DATA / "schema", "a+", encoding="ascii") as file:
        fcntl.flock(file, fcntl.LOCK_EX)
        file.seek(0)
        found = file.read() or "1"
        if found > schema:
            sys.exit("unsupported schema version")
        file.truncate(0)
        file.write(schema)
    server = http.server.ThreadingHTTPServer(("0.0.0.0", int(os.environ["PORT"])), Handler)
    signal.signal(signal.SIGTERM, lambda *_: threading.Thread(target=server.shutdown).start())
    server.serve_forever()


if "--probe" in sys.argv:
    try:
        with urllib.request.urlopen(sys.argv[-1], timeout=5) as reply:
            print(json.dumps({"status": reply.status, "body": json.load(reply)}))
    except urllib.error.HTTPError as error:
        print(json.dumps({"status": error.code, "body": None}))
elif "--snapshot-data" in sys.argv:
    live = pathlib.Path("/live/schema")
    (DATA / "schema").write_text(live.read_text() if live.exists() else "1")
else:
    serve()

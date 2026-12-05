#!/usr/bin/env python3
"""Echo hub: records what the `hf` client sends and answers the minimum to keep it going.

Every exchange is appended as one JSON line to $ECHO_LOG. Responses are scripted so
the client walks its whole upload and download flow; nothing here is Hodei.

Environment:
  ECHO_PORT        port to listen on (0 = pick a free one, written to $ECHO_PORTFILE)
  ECHO_LOG         jsonl transcript
  ECHO_PORTFILE    where to write the chosen port
  ECHO_PREFIX      path prefix the client uses, e.g. /hf/hf-hosted
  ECHO_TRANSFER    what the LFS batch answers as the chosen transfer: basic|xet|none
  ECHO_UPLOAD_MODE regular|lfs (per-file answer of the preupload)
"""

import base64
import hashlib
import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(os.environ.get("ECHO_PORT", "0"))
LOG = os.environ["ECHO_LOG"]
PORTFILE = os.environ.get("ECHO_PORTFILE")
PREFIX = os.environ.get("ECHO_PREFIX", "").rstrip("/")
TRANSFER = os.environ.get("ECHO_TRANSFER", "basic")
UPLOAD_MODE = os.environ.get("ECHO_UPLOAD_MODE", "regular")
# ECHO_FAIL="preupload=403,put=500,commit=409": force a status on a route, once per key.
FAIL = {}
for item in filter(None, os.environ.get("ECHO_FAIL", "").split(",")):
    route, status = item.split("=")
    FAIL[route.strip()] = int(status)
FAIL_LOCK = threading.Lock()

LOCK = threading.Lock()
COUNTER = {"n": 0}
BLOBS = {}  # sha256 -> bytes
REPOS = set()
COMMITS = {}  # repo -> {file: sha256}
LOG_FILE = open(LOG, "a", buffering=1)

# A 40-hex and a 64-hex commit, both legal for `valid_revision`.
COMMIT = hashlib.sha256(b"echo-commit").hexdigest()


def note(kind, **fields):
    with LOCK:
        COUNTER["n"] += 1
        record = {"n": COUNTER["n"], "label": os.environ.get("ECHO_LABEL", ""), "kind": kind}
        record.update(fields)
        LOG_FILE.write(json.dumps(record, ensure_ascii=False) + "\n")


def body_summary(body):
    """The body as a transcript entry: length, digest, and text when it is text."""
    summary = {"len": len(body), "sha256": hashlib.sha256(body).hexdigest()}
    try:
        text = body.decode("utf-8")
    except UnicodeDecodeError:
        summary["binary_prefix_hex"] = body[:32].hex()
        return summary
    limit = 6000
    summary["text"] = text if len(text) <= limit else text[:limit] + "...<truncated>"
    return summary


def headers_of(handler):
    out = {}
    for name, value in handler.headers.items():
        out[name.lower()] = value
    return out


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    # --- plumbing ---------------------------------------------------------

    def read_body(self):
        encoding = (self.headers.get("Transfer-Encoding") or "").lower()
        if "chunked" in encoding:
            chunks = []
            while True:
                line = self.rfile.readline().strip()
                size = int(line.split(b";")[0], 16)
                if size == 0:
                    self.rfile.readline()
                    break
                chunks.append(self.rfile.read(size))
                self.rfile.readline()
            return b"".join(chunks)
        length = int(self.headers.get("Content-Length") or 0)
        return self.rfile.read(length) if length else b""

    def reply(self, status, body=b"", content_type="application/json", extra=None):
        self.send_response(status)
        sent = {}
        if content_type:
            self.send_header("Content-Type", content_type)
            sent["content-type"] = content_type
        for name, value in (extra or {}).items():
            self.send_header(name, value)
            sent[name.lower()] = value
        self.send_header("Content-Length", str(len(body)))
        sent["content-length"] = str(len(body))
        self.end_headers()
        self.response_headers = sent
        if body and self.command != "HEAD":
            self.wfile.write(body)
        return status, body

    def record(self, status, body, note_body=True):
        entry = {
            "method": self.command,
            "path": self.path,
            "headers": headers_of(self),
            "response_status": status,
            "response_headers": getattr(self, "response_headers", {}),
        }
        if note_body:
            entry["request_body"] = self.the_summary(self.request_body)
            entry["response_body"] = self.the_summary(body) if body else None
        note("exchange", **entry)

    def the_summary(self, body):
        """The summary of a body, whatever it is: a failure here must not lose the exchange."""
        try:
            return body_summary(body)
        except Exception as error:
            return {"error": repr(error), "len": len(body)}

    def handle_one_request(self):
        self.request_body = b""
        self.response_headers = {}
        return BaseHTTPRequestHandler.handle_one_request(self)

    # --- the scripted hub -------------------------------------------------

    def route(self):
        body = self.read_body()
        self.request_body = body
        path = self.path.split("?", 1)[0]
        query = self.path.split("?", 1)[1] if "?" in self.path else ""
        method = self.command
        rest = path[len(PREFIX):] if PREFIX and path.startswith(PREFIX) else path
        forced = self.the_forced_failure(rest, method)
        if forced is not None:
            return self.reply(forced, b'{"error":"echo hub was told to fail here"}')

        if method == "POST" and rest == "/api/repos/create":
            payload = json.loads(body)
            repo = payload["name"]
            if payload.get("organization"):
                repo = payload["organization"] + "/" + payload["name"]
            REPOS.add(repo)
            # The client strips its own endpoint from this url to read `namespace/name`.
            return self.reply(200, json.dumps({"url": self.origin() + PREFIX + "/" + repo}).encode())

        if method == "POST" and rest.startswith("/api/models/") and "/preupload/" in rest:
            payload = json.loads(body)
            files = [
                {"path": f["path"], "uploadMode": UPLOAD_MODE, "shouldIgnore": False}
                for f in payload["files"]
            ]
            return self.reply(200, json.dumps({"files": files}).encode())

        if method == "POST" and rest.endswith(".git/info/lfs/objects/batch"):
            payload = json.loads(body)
            repo = rest[len("/api/"):-len(".git/info/lfs/objects/batch")]
            objects = []
            for obj in payload["objects"]:
                oid = obj["oid"]
                if oid in BLOBS:
                    objects.append({"oid": oid, "size": obj["size"], "actions": None})
                    continue
                objects.append({
                    "oid": oid,
                    "size": obj["size"],
                    "actions": {
                        "upload": {"href": f"{self.origin()}{PREFIX}/lfs/put/{oid}", "header": {}},
                        "verify": {"href": f"{self.origin()}{PREFIX}/lfs/verify/{oid}"},
                    },
                })
            answer = {"objects": objects}
            if TRANSFER != "none":
                answer["transfer"] = TRANSFER
            return self.reply(200, json.dumps(answer).encode())

        if method == "PUT" and rest.startswith("/lfs/put/"):
            oid = rest[len("/lfs/put/"):]
            BLOBS[oid] = body
            return self.reply(200)

        if method == "POST" and rest.startswith("/lfs/verify/"):
            return self.reply(200, b"{}")

        if method == "POST" and "/commit/" in rest:
            lines = [json.loads(line) for line in body.splitlines() if line.strip()]
            repo = rest[len("/api/models/"):rest.index("/commit/")]
            files = dict(COMMITS.get(repo, {}))
            for item in lines:
                if item["key"] == "file":
                    content = base64.b64decode(item["value"]["content"])
                    digest = hashlib.sha256(content).hexdigest()
                    BLOBS[digest] = content
                    files[item["value"]["path"]] = digest
                elif item["key"] == "lfsFile":
                    files[item["value"]["path"]] = item["value"]["oid"]
                elif item["key"] == "deletedFile":
                    files.pop(item["value"]["path"], None)
            COMMITS[repo] = files
            return self.reply(200, json.dumps({"commitUrl": self.origin() + PREFIX + "/" + repo + "/commit/" + COMMIT, "commitOid": COMMIT}).encode())

        if method in ("GET", "HEAD") and rest.startswith("/api/models/") and "/revision/" in rest:
            repo = rest[len("/api/models/"):rest.index("/revision/")]
            files = COMMITS.get(repo, {})
            doc = {"id": repo, "sha": COMMIT, "siblings": [{"rfilename": f} for f in sorted(files)]}
            return self.reply(200, json.dumps(doc).encode())

        if method == "GET" and rest.startswith("/api/models/") and "/tree/" in rest:
            repo = rest[len("/api/models/"):rest.index("/tree/")]
            files = COMMITS.get(repo, {})
            items = [{"type": "file", "oid": oid, "size": len(BLOBS.get(oid, b"")), "path": name}
                     for name, oid in sorted(files.items())]
            return self.reply(200, json.dumps(items).encode())

        if method in ("GET", "HEAD") and "/resolve/" in rest:
            parts = rest.strip("/").split("/")
            repo = "/".join(parts[:2])
            filename = "/".join(parts[4:])
            oid = COMMITS.get(repo, {}).get(filename)
            if oid is None:
                return self.reply(404, b'{"error":"no such file"}')
            meta = {
                "X-Repo-Commit": COMMIT,
                "X-Linked-Etag": '"%s"' % oid,
                "X-Linked-Size": str(len(BLOBS.get(oid, b""))),
                "Location": f"{PREFIX}/cdn-lfs/{repo}/{oid}/{filename}",
            }
            return self.reply(302, b"", None, meta)

        if method in ("GET", "HEAD") and rest.startswith("/cdn-lfs/"):
            # /cdn-lfs/{owner}/{name}/{oid}/{filename...}
            parts = rest.strip("/").split("/")
            oid = parts[3]
            content = BLOBS.get(oid, b"")
            if oid not in BLOBS:
                return self.reply(404, b'{"error":"echo hub holds no such blob"}')
            # The client reads its metadata from the FINAL response of the redirect.
            meta = {
                "ETag": '"%s"' % oid,
                "X-Repo-Commit": COMMIT,
                "X-Linked-Etag": '"%s"' % oid,
                "X-Linked-Size": str(len(content)),
            }
            return self.reply(200, content, "application/octet-stream", meta)

        return self.reply(404, b'{"error":"echo hub does not know this route"}')

    def the_forced_failure(self, rest, method):
        """The status ECHO_FAIL asks for on this route, each key at most once."""
        route = None
        if rest == "/api/repos/create":
            route = "create"
        elif "/preupload/" in rest:
            route = "preupload"
        elif rest.endswith(".git/info/lfs/objects/batch"):
            route = "batch"
        elif rest.startswith("/lfs/put/"):
            route = "put"
        elif rest.startswith("/lfs/verify/"):
            route = "verify"
        elif "/commit/" in rest:
            route = "commit"
        elif rest.startswith("/cdn-lfs/"):
            route = "blob"
        elif "/tree/" in rest:
            route = "tree"
        elif "/resolve/" in rest:
            route = "resolve"
        if route is None or route not in FAIL:
            return None
        with FAIL_LOCK:
            return FAIL.pop(route)

    def origin(self):
        return "http://127.0.0.1:%d" % self.server.server_address[1]

    def run_method(self):
        try:
            status, response = self.route()
        except Exception as error:  # record the failure, answer 500, keep going
            note("handler_error", path=self.path, error=repr(error))
            status, response = self.reply(500, json.dumps({"error": repr(error)}).encode())
        self.record(status, response)

    do_GET = do_HEAD = do_POST = do_PUT = do_DELETE = do_PATCH = run_method


server = ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
server.daemon_threads = True
if PORTFILE:
    with open(PORTFILE, "w") as handle:
        handle.write(str(server.server_address[1]))
note("listening", port=server.server_address[1], prefix=PREFIX, transfer=TRANSFER, upload_mode=UPLOAD_MODE)
server.serve_forever()

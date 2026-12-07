#!/usr/bin/env python3
"""A minimal in-memory double of the Garage admin API v2.

It implements only the endpoints charts/hodei-artifacts templates call against
the admin API: GetClusterStatus, GetClusterHealth, UpdateClusterLayout,
ApplyClusterLayout, GetBucketInfo, CreateBucket, GetKeyInfo, ImportKey and
AllowBucketKey. Every request is appended to a log file as "METHOD /path"
(POST lines carry the JSON body) so a test can assert which mutations
happened and what they staged.

The double grew a cluster of N nodes (--nodes) of which K are connected
(--connected) so the bootstrap reconciler can be exercised against a PARTIAL
cluster: a 200 from the admin API with fewer connected members than the
StatefulSet expects must be rejected by the reconciler, never declared as a
layout. --version seeds the current layout version.

Usage: garage-admin-double.py PORT_FILE REQUEST_LOG TOKEN
       [--fail ENDPOINT=STATUS]... [--nodes N] [--connected K] [--version V]
       [--roles M]
It binds 127.0.0.1 on an ephemeral port, writes the port to PORT_FILE and
serves until it is terminated. No external network is used. --roles M seeds
the first M nodes with an already assigned role (zone "dc1-<i>", capacity
9999): an incremental reconciler must never re-stage them. --seed-key ID
imports an S3 key up front: the reconciler must then skip the import (the
real API returns 409 KeyAlreadyExists on any re-import of an id that once
existed, and 400 InvalidRequest on an id that is not GK followed by 24 hex
characters; both are modelled here). --race-import makes the first
GetKeyInfo of an unknown key answer 404 while creating the key anyway,
as a sibling reconciler would between the pre-check and the import.
"""
import json
import re
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.parse import parse_qs, urlparse

BUCKET_ID = "cd" * 32


def node_id(index):
    return ("%02x" % index) * 32


state = {"roles": {}, "staged": [], "layout_version": 0, "buckets": {}, "keys": set(), "applied": False, "raced": False}
port_file, request_log, token = sys.argv[1:4]
failures = {}
nodes_total = 1
connected = None
seeded_roles = 0
seed_key = None
race_import = False
rest = sys.argv[4:]
while rest:
    flag = rest[0]
    if flag == "--fail" and len(rest) >= 2:
        endpoint, status = rest[1].split("=")
        failures[endpoint] = int(status)
        rest = rest[2:]
    elif flag == "--nodes" and len(rest) >= 2:
        nodes_total = int(rest[1])
        rest = rest[2:]
    elif flag == "--connected" and len(rest) >= 2:
        connected = int(rest[1])
        rest = rest[2:]
    elif flag == "--version" and len(rest) >= 2:
        state["layout_version"] = int(rest[1])
        rest = rest[2:]
    elif flag == "--roles" and len(rest) >= 2:
        seeded_roles = int(rest[1])
        rest = rest[2:]
    elif flag == "--seed-key" and len(rest) >= 2:
        seed_key = rest[1]
        rest = rest[2:]
    elif flag == "--race-import":
        race_import = True
        rest = rest[1:]
    else:
        sys.exit("bad arguments")
if seed_key:
    state["keys"].add(seed_key)
if connected is None:
    connected = nodes_total
for i in range(seeded_roles):
    state["roles"][node_id(i)] = {"zone": "dc1-%d" % i, "capacity": 9999, "tags": []}


def cluster_nodes():
    out = []
    for i in range(nodes_total):
        up = i < connected
        out.append({
            "id": node_id(i),
            "isUp": up,
            "draining": False,
            "addr": ("10.0.0.%d:3901" % i) if up else None,
            "hostname": "garage-%d" % i,
            "role": state["roles"].get(node_id(i)),
        })
    return out


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, status, body):
        # Real Garage (serde_json::to_string_pretty) emits PRETTY-PRINTED
        # JSON; the double mirrors that so the reconciler is exercised
        # against the shape the real server produces. The REQUEST log below
        # stays compact: it is the harness's own grep surface.
        data = json.dumps(body, indent=2).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def handle_any(self, method):
        url = urlparse(self.path)
        length = int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(length) or b"{}")
        query = parse_qs(url.query)
        name = url.path.rsplit("/", 1)[-1]
        with open(request_log, "a") as log:
            if method == "POST":
                log.write(f"{method} {url.path} {json.dumps(body, separators=(',', ':'))}\n")
            else:
                log.write(f"{method} {url.path}\n")
        if self.headers.get("Authorization") != f"Bearer {token}":
            return self.reply(403, {"message": "bad token"})
        if not url.path.startswith("/v2/"):
            return self.reply(404, {"message": "unknown route"})
        if name in failures:
            return self.reply(failures[name], {"message": "injected failure"})
        if name == "GetClusterStatus" and method == "GET":
            return self.reply(200, {
                "layoutVersion": state["layout_version"],
                "nodes": cluster_nodes(),
            })
        if name == "GetClusterHealth" and method == "GET":
            healthy = state["applied"] and connected == nodes_total
            return self.reply(200, {
                "status": "healthy" if healthy else "degraded",
                "knownNodes": nodes_total,
                "connectedNodes": connected,
                "storageNodes": len(state["roles"]),
                "storageNodesUp": len([1 for i in range(nodes_total) if i < connected and node_id(i) in state["roles"]]),
                "partitions": 256,
                "partitionsQuorum": 256 if healthy else 0,
                "partitionsAllOk": 256 if healthy else 0,
            })
        if name == "UpdateClusterLayout" and method == "POST":
            roles = body.get("roles") or []
            if not roles or not all(r.get("id") and (r.get("zone") or r.get("remove")) for r in roles):
                return self.reply(400, {"message": "bad roles"})
            state["staged"] = roles
            return self.reply(200, {"version": state["layout_version"] + 1})
        if name == "ApplyClusterLayout" and method == "POST":
            if body.get("version") != state["layout_version"] + 1 or not state["staged"]:
                return self.reply(400, {"message": "bad version"})
            for role in state.pop("staged"):
                if role.get("remove"):
                    state["roles"].pop(role["id"], None)
                else:
                    state["roles"][role["id"]] = {
                        "zone": role["zone"], "capacity": role.get("capacity"), "tags": role.get("tags", []),
                    }
            state["layout_version"] += 1
            state["applied"] = True
            return self.reply(200, {"layout": {"version": state["layout_version"]}})
        if name == "GetBucketInfo" and method == "GET":
            alias = query.get("globalAlias", [""])[0]
            if alias in state["buckets"]:
                return self.reply(200, {"id": state["buckets"][alias], "globalAliases": [alias], "keys": []})
            return self.reply(404, {
                "code": "NoSuchBucket",
                "message": "Bucket %s not found" % alias,
                "region": "garage",
                "path": "/v2/GetBucketInfo",
            })
        if name == "CreateBucket" and method == "POST":
            alias = body.get("globalAlias")
            if not alias:
                return self.reply(400, {"message": "no alias"})
            if alias in state["buckets"]:
                # The real API refuses to create an alias that is taken,
                # even by this same bucket.
                return self.reply(409, {
                    "code": "BucketAlreadyExists",
                    "message": "Bucket already exists",
                    "region": "garage",
                    "path": "/v2/CreateBucket",
                })
            state["buckets"][alias] = BUCKET_ID
            return self.reply(200, {"id": BUCKET_ID, "globalAliases": [alias], "keys": []})
        if name == "GetKeyInfo" and method == "GET":
            key = query.get("id", [""])[0]
            if key in state["keys"]:
                return self.reply(200, {"accessKeyId": key})
            if race_import and not state["raced"]:
                # A sibling reconciler creates the key between this
                # pre-check and the import that follows it.
                state["raced"] = True
                state["keys"].add(key)
            return self.reply(404, {
                "code": "NoSuchAccessKey",
                "message": "Access key not found: %s" % key,
                "region": "garage",
                "path": "/v2/GetKeyInfo",
            })
        if name == "ImportKey" and method == "POST":
            access_key = body.get("accessKeyId") or ""
            if not (access_key and body.get("secretAccessKey")):
                return self.reply(400, {"message": "bad key"})
            if not re.fullmatch(r"GK[0-9a-f]{24}", access_key):
                # The real API reports an unusable id like this, with the
                # shape it expects named in the message.
                return self.reply(400, {
                    "code": "InvalidRequest",
                    "message": "Bad request: Invalid key format: The specified key ID is not a valid Garage key ID (starts with `GK`, followed by 12 hex-encoded bytes)",
                    "region": "garage",
                    "path": "/v2/ImportKey",
                })
            if access_key in state["keys"]:
                # The real API refuses to ever re-create an id that once
                # existed in the data store, even after a deletion.
                return self.reply(409, {
                    "code": "KeyAlreadyExists",
                    "message": "Key %s already exists in data store. Even if it is deleted, we can't let you create a new key with the same ID. Sorry." % access_key,
                    "region": "garage",
                    "path": "/v2/ImportKey",
                })
            state["keys"].add(access_key)
            return self.reply(200, {"accessKeyId": access_key})
        if name == "AllowBucketKey" and method == "POST":
            if body.get("bucketId") != BUCKET_ID or body.get("accessKeyId") not in state["keys"]:
                return self.reply(400, {"message": "bad grant"})
            return self.reply(200, {"id": BUCKET_ID})
        return self.reply(404, {"message": "unknown endpoint"})

    def do_GET(self):
        self.handle_any("GET")

    def do_POST(self):
        self.handle_any("POST")


server = HTTPServer(("127.0.0.1", 0), Handler)
with open(port_file, "w") as handle:
    handle.write(str(server.server_address[1]))
server.serve_forever()

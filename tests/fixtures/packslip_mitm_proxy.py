#!/usr/bin/env python3
"""A CONNECT proxy that terminates TLS for one host and forwards to a local server.

The `mise` client of the packslip profile always speaks HTTPS, and it
refuses a project name that carries an IP or a port. A test therefore needs
a name of a host and a certificate for it, and the name has to resolve to
the machine that runs the test.

This proxy is that: it accepts `CONNECT <host>:443`, answers the tunnel,
terminates the TLS with the certificate of the laboratory, and forwards
every request to a plain HTTP server on the loopback. Nothing leaves the
machine and nothing is resolved in the outside.

Every request is appended to a log file, so a test can tell a download
that happened from one that did not. Every `CONNECT` is appended as well,
**including the ones for a host other than the one of the laboratory**: a
claim such as "the client asked nobody else" is only a measurement if the
tunnels that went somewhere else are recorded too.

The log has two kinds of line:
  - `CONNECT <host>:<port>` for a tunnel, whatever the host is;
  - `<METHOD> <path>` for a request inside a tunnel.

Usage:
    packslip_mitm_proxy.py HOST UPSTREAM_PORT CERT KEY LISTEN_PORT LOG
"""
import http.client
import os
import socket
import ssl
import sys
import threading

HOST = sys.argv[1]
UPSTREAM_PORT = int(sys.argv[2])
CERT = sys.argv[3]
KEY = sys.argv[4]
LISTEN_PORT = int(sys.argv[5])
LOG = sys.argv[6]


def log_line(line):
    with open(LOG, "a", encoding="utf-8") as handle:
        handle.write(f"{line}\n")


def log_request(method, path):
    log_line(f"{method} {path}")


def log_connect(target):
    """Records the tunnel, whatever the host it names."""
    log_line(f"CONNECT {target}")


def read_request(rfile):
    """Reads one request from a buffered stream. None at the end of it."""
    line = rfile.readline()
    if not line:
        return None
    parts = line.decode("latin-1").rstrip("\r\n").split(" ")
    if len(parts) < 2:
        return None
    method, path = parts[0], parts[1]
    headers = []
    while True:
        header = rfile.readline()
        if not header or header in (b"\r\n", b"\n"):
            break
        headers.append(header.decode("latin-1").rstrip("\r\n"))
    return method, path, headers


def forward(method, path, headers):
    """Sends the request to the upstream and returns the raw response."""
    upstream_path = path
    if upstream_path.startswith("https://"):
        upstream_path = "/" + upstream_path.split("/", 3)[3]
    connection = http.client.HTTPConnection("127.0.0.1", UPSTREAM_PORT, timeout=30)
    forwarded = []
    for header in headers:
        name = header.split(":", 1)[0].strip().lower()
        if name in ("host", "connection", "accept-encoding"):
            continue
        forwarded.append(header)
    connection.putrequest(method, upstream_path, skip_host=True, skip_accept_encoding=True)
    connection.putheader("Host", HOST)
    for header in forwarded:
        connection.putheader(*header.split(":", 1))
    connection.endheaders()
    response = connection.getresponse()
    body = response.read()
    status = response.status
    reason = response.reason
    response_headers = response.getheaders()
    connection.close()
    lines = [f"HTTP/1.1 {status} {reason}"]
    for name, value in response_headers:
        if name.lower() in ("transfer-encoding", "content-length", "connection"):
            continue
        lines.append(f"{name}: {value}")
    lines.append(f"Content-Length: {len(body)}")
    lines.append("Connection: close")
    return ("\r\n".join(lines) + "\r\n\r\n").encode("latin-1") + body


def serve_tls(conn):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(CERT, KEY)
    try:
        tls = context.wrap_socket(conn, server_side=True)
    except Exception:  # noqa: BLE001
        conn.close()
        return
    try:
        rfile = tls.makefile("rb")
        wfile = tls.makefile("wb")
        while True:
            request = read_request(rfile)
            if request is None:
                break
            method, path, headers = request
            log_request(method, path)
            wfile.write(forward(method, path, headers))
            wfile.flush()
    except Exception:  # noqa: BLE001
        pass
    finally:
        try:
            tls.close()
        except OSError:
            pass


def handle(conn):
    try:
        rfile = conn.makefile("rb")
        line = rfile.readline()
        if not line:
            return
        parts = line.decode("latin-1").rstrip("\r\n").split(" ")
        if parts and parts[0] == "CONNECT":
            target = parts[1]
            host = target.split(":")[0]
            # The tunnel is recorded before it is refused: a host that was
            # asked for is a host that was contacted, and a test that says
            # nobody else was asked for has to be able to see it.
            log_connect(target)
            if host != HOST:
                conn.close()
                return
            conn.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            serve_tls(conn)
            return
        # An absolute-form request without a tunnel.
        method, path = parts[0], parts[1]
        headers = []
        while True:
            header = rfile.readline()
            if not header or header in (b"\r\n", b"\n"):
                break
            headers.append(header.decode("latin-1").rstrip("\r\n"))
        log_request(method, path)
        conn.sendall(forward(method, path, headers))
    except Exception:  # noqa: BLE001
        pass
    finally:
        try:
            conn.close()
        except OSError:
            pass


def main():
    server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("127.0.0.1", LISTEN_PORT))
    server.listen(16)
    sys.stderr.write(f"proxy listening on 127.0.0.1:{LISTEN_PORT} for {HOST}\n")
    sys.stderr.flush()
    while True:
        conn, _ = server.accept()
        threading.Thread(target=handle, args=(conn,), daemon=True).start()


if __name__ == "__main__":
    main()

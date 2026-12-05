#!/usr/bin/env python3
"""Renders the measured contract from the echo hub transcript.

Reads target/hsp369/transcript.jsonl and writes the transaction table of the
document, so the document is derived from the artifact and not from memory.
"""

import json
import os
import sys

TRANSCRIPT = os.environ.get(
    "HF_CONTRACT_TRANSCRIPT",
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "transcript.jsonl"),
)

# The runs that form the contract, in the order they are told.
RUNS = [
    ("m1-repo-create", "repo create"),
    ("m4", "alta y lectura de un modelo pequeno, LFS"),
    ("m6", "alta y lectura, el `GET` de bytes presente"),
    ("m7-big", "fichero de 32 MiB, una sola parte"),
    ("m8-regular", "modo regular, el contenido en el commit"),
    ("m9-noxet", "Xet desactivado en el cliente"),
]

INTERESTING = (
    "authorization", "content-type", "content-length", "accept", "accept-encoding",
    "user-agent", "range", "location", "etag", "x-repo-commit", "x-linked-etag",
    "x-linked-size", "transfer-encoding", "x-amzn-trace-id",
)


def load(path):
    records = []
    with open(path) as handle:
        for line in handle:
            line = line.strip()
            if line:
                records.append(json.loads(line))
    return records


def the_exchanges(records, label):
    """The exchanges of a run, in order, with its label prefix."""
    return [r for r in records if r.get("label") == label and r.get("kind") == "exchange"]


def body_of(record, side="request_body"):
    body = record.get(side)
    if not body:
        return None
    text = body.get("text")
    if text is None:
        prefix = body.get("binary_prefix_hex", "")
        return f"<{body.get('len', 0)} bytes binarios; sha256={body.get('sha256', '')[:16]}...; inicio={prefix}>"
    if len(text) > 1400:
        return text[:1400] + f"\n...<recortado; {body.get('len', 0)} bytes en total>"
    return text


def the_table(records, label):
    lines = []
    lines.append("| # | Metodo | Camino | Estado | Auth | Cuerpo |")
    lines.append("| --- | --- | --- | --- | --- | --- |")
    for record in the_exchanges(records, label):
        headers = record.get("headers", {})
        auth = "si" if "authorization" in headers else "NO"
        size = (record.get("request_body") or {}).get("len", 0)
        lines.append(
            "| {n} | `{m}` | `{p}` | {s} | {a} | {b} bytes |".format(
                n=record["n"],
                m=record["method"],
                p=record["path"],
                s=record["response_status"],
                a=auth,
                b=size,
            )
        )
    return lines


def the_detail(records, label, titles):
    lines = []
    for record in the_exchanges(records, label):
        headers = record.get("headers", {})
        response_headers = record.get("response_headers") or {}
        request_body = body_of(record)
        response_body = body_of(record, "response_body")
        lines.append("")
        lines.append(f"#### #{record['n']} `{record['method']} {record['path']}` -> {record['response_status']}")
        lines.append("")
        lines.append("Cabeceras de la peticion:")
        lines.append("")
        lines.append("```")
        for name in INTERESTING:
            if name in headers:
                lines.append(f"{name}: {headers[name]}")
        lines.append("```")
        if request_body is not None:
            lines.append("")
            lines.append("Cuerpo de la peticion:")
            lines.append("")
            lines.append("```")
            lines.append(request_body)
            lines.append("```")
        lines.append("")
        lines.append("Cabeceras de la respuesta:")
        lines.append("")
        lines.append("```")
        for name, value in response_headers.items():
            if name == "location":
                continue
            lines.append(f"{name}: {value}")
        if "location" in response_headers:
            lines.append(f"location: {response_headers['location']}")
        lines.append("```")
        if response_body is not None:
            lines.append("")
            lines.append("Cuerpo de la respuesta:")
            lines.append("")
            lines.append("```")
            lines.append(response_body)
            lines.append("```")
    return lines


def main():
    records = load(TRANSCRIPT)
    out = []
    for label, title in RUNS:
        if not the_exchanges(records, label):
            continue
        out.append("")
        out.append(f"### {title}")
        out.append("")
        out.append(f"Corrida de medicion: `{label}`.")
        out.append("")
        out.extend(the_table(records, label))
        out.append("")
        out.append("<details><summary>Transcripcion completa de la corrida</summary>")
        out.append("")
        out.extend(the_detail(records, label, title))
        out.append("")
        out.append("</details>")
    sys.stdout.write("\n".join(out) + "\n")


if __name__ == "__main__":
    main()

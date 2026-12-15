# Provenance contract fixtures (`hodei-artifacts`)

Deterministic, **real** conformance fixtures for the authenticated build
provenance the execution receipt adapter admits: DSSE envelopes over an
in-toto Statement v1 with the SLSA provenance predicate, signed with ECDSA
P-256 / SHA-256 over the PAE, exactly what the chain verifier of
`hodei-evidence` checks.

Everything in this directory is a test fixture. It is committed on purpose so
that the Rust test-suite is reproducible byte-for-byte on any machine.

---

## WARNING - throwaway test key

`producer-root-public-point.hex` is the public point of a **throwaway test
key**. The private scalar is derived from a fixed label (see below) and is
therefore **publicly known and completely worthless** outside this suite. It
exists only so the verifier can be exercised against real cryptography. Never
reuse this key pair, this label, or this key id outside of these tests.

---

## Files

| File | What it is |
| --- | --- |
| `producer-root-public-point.hex` | The raw uncompressed public point (65 bytes, hex, `04` prefix) of the producer root the fixtures are signed with. |
| `provenance-good.dsse.json` | The good statement: subject = the artifact digest, builder and issuer pinned, invocation bound to the run, the source revision among the materials. |
| `provenance-foreign-builder.dsse.json` | Same subject and run, builder OUTSIDE the expectation (still signed by the same root): a correct checksum never vouches a builder. |
| `provenance-wrong-digest.dsse.json` | The statement speaks about another digest: subject mismatch. |
| `provenance-unbound-run.dsse.json` | The invocation is not the run of the receipt: binding failure. |
| `provenance-bad-signature.dsse.json` | The good statement with the last DER signature byte flipped: the signature does not hold. |
| `provenance-revised.dsse.json` | The revision of the good statement: same binding, finish one minute later, different content. |

## The contract the fixtures conform to

`hodei.pipelinek.provenance/1`, admitted by the receipt adapter:

- DSSE payload type `application/vnd.in-toto+json`, statement type
  `https://in-toto.io/Statement/v1`, predicate type
  `https://slsa.dev/provenance/v1`.
- One subject naming the artifact digest under `sha256`.
- `predicate.runDetails.builder.id` = the builder the deployment pins.
- `predicate.runDetails.metadata.invocationId` = the run id of the receipt
  the statement derives from.
- `predicate.buildDefinition.resolvedDependencies` carries the source
  revision as a material: under `gitCommit` for the 40-character form and
  under `sha256` for the 64-character form.
- `predicate.runDetails.metadata.finishedOn` inside the same time bounds a
  receipt finish time lives in.

## The key pair

- Curve: **NIST P-256 / secp256r1**, ECDSA with SHA-256, DER signatures.
- Key id used in every DSSE signature: **`pipelinek-producer-root-v1`**.
- Issuer the root is pinned to: **`pipelinek.example`**.
- Public point (65 raw bytes, `04 || X || Y`, hex):

```
0442ad1fb35e76bbed642caeb7de69800fa0b987c9d662eeba392180bfd91d7057471ec6f4e07ed175345838570d451814c1893070b0679f4f75e0e4c6209f5bac
```

### Deterministic derivation (so anybody can regenerate the same key)

```python
from cryptography.hazmat.primitives.asymmetric import ec
import hashlib

ORDER = 0xFFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551
scalar = int.from_bytes(
    hashlib.sha256(
        b"hodei-artifacts-fixture-key-pipelinek-provenance-p256-v1"
    ).digest(),
    "big",
) % (ORDER - 1) + 1
key = ec.derive_private_key(scalar, ec.SECP256R1())
```

The signature is computed over the **DSSE Pre-Authentication Encoding** of
the payload (no prehashing), exactly as the recipe of the `hodei-evidence`
fixtures describes it.

## Fixed values (recomputable)

| Value | Where |
| --- | --- |
| `pipelinek provenance artifact body\n` | The bytes of the artifact; their sha256 is the subject digest of the good statements. |
| `25ab40e85db079f6b9b33e5e187fdf164b44b5a2018c3d1856971e4f790d54ac` | That subject digest. |
| `d4f0b1c2-3a4e-4f5a-8b7c-9d0e1f2a3b4c` | The run id of the bound receipt. |
| `0123456789abcdef0123456789abcdef01234567` | The source revision, carried as a `gitCommit` material. |
| `https://builders.pipelinek.example/pipelinek/0.97.0` | The builder the statements name and the deployment pins. |
| `https://builders.foreign.example/other@v1` | The builder of the foreign statement. |
| `2026-12-01T10:00:00Z` | `finishedOn` of the good statements. |
| `2026-12-01T10:01:00Z` | `finishedOn` of the revision. |

All JSON files are pretty-printed with **2-space indentation** and end with a
**trailing newline**.

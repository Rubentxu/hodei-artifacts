# Hodei Artifacts

> **Part of the [Hodei](https://github.com/hodei-security-platform) security platform** · [Versión en español](README.es.md)

**hodei-artifacts** is the Rust-native artifact registry of **Hodei**: multi-format package hosting, content-addressed storage, Cedar ABAC authorization, and security audit logging in a single standalone binary.

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Rust Edition: 2024](https://img.shields.io/badge/Rust-Edition%202024-orange)](https://www.rust-lang.org/)

> **Implementation status:** implemented, verified, and excluded capabilities are tracked in **[ARCHITECTURE_STATUS.md](ARCHITECTURE_STATUS.md)**.

![Animated demo: hodei-artifacts starts, publishes and pulls a Raw blob and a Maven package, and verifies the digests](docs/community/quickstart-demo.gif)

*Real recording of `scripts/community-quickstart.sh run` (digests and ports vary per run). Re-generate it with [`scripts/render-demo.sh`](scripts/render-demo.sh); source recording: [`quickstart-demo.cast`](docs/community/quickstart-demo.cast).*

---

## Production profile: Dgraph + S3 (HSP-314 F2)

The default build and the release archive/OCI image are the **graph profile**: a Dgraph Alpha is the single metadata authority and the bytes live in S3 (`RUN_MODE=dgraph`, `config/dgraph.toml`). The embedded SurrealDB/RocksDB engine and the `legacy` feature were retired in HSP-314 F4: the graph is the only profile and a deployment without `[graph]` is refused with `GRAPH_PROFILE_REQUIRED`. Deploy with [`compose.external.yaml`](compose.external.yaml) (Dgraph + Garage + API), [`compose.yaml`](compose.yaml) (API only, bring your own Dgraph and S3) or the [Helm chart](charts/hodei-artifacts/README.md); see [`docs/community/operations.md`](docs/community/operations.md). The risk facts and the CVE reactor (`POST /api/v1/advisories/accept`) run over Dgraph (HSP-314 F3a/F3b-3); the investigation surface (`POST /api/v1/investigations` and its freshness check) also runs over Dgraph (HSP-314 F3c) once `investigation_api_enabled` is set; if the alpha does not answer it fails closed with a `503`, never an empty report.

## 60-Second Quickstart (No Rust Required)

> **Graph-profile lab.** The lab below runs the released binary on the graph profile: the script starts a throwaway Dgraph (Zero + Alpha with ACL) and a LocalStack S3 with Podman (`hodei-community-*`, removed when it ends), or uses yours with `--graph-endpoint`, `--s3-endpoint` and `--s3-bucket`. Without Podman and without endpoints it exits 77 (`NOT_RUN`) instead of pretending it ran.

Run an isolated local lab from the release archive — starts the server, mints an ephemeral JWT, creates `raw` + `maven2` repositories, publishes & pulls packages, and verifies digests:

```bash
# VERSION and TARGET select the archive: see "Where the archive comes from" below.
VERSION=0.2.0
TARGET=x86_64-unknown-linux-gnu
PKG="hodei-artifacts-api-$VERSION-$TARGET"

# Verify the digest of the archive, then unpack and run it.
sha256sum -c --ignore-missing "${SUMS:-$PKG.tar.gz.sha256}"
tar -xzf "$PKG.tar.gz" && cd "$PKG"
./community-quickstart.sh run
```

**Where the archive comes from.** `VERSION` and `TARGET` are the two placeholders the block resolves (`TARGET` is `rustc -vV | sed -n 's/^host: //p'` on the machine that built it). Releases are published at <https://github.com/Rubentxu/hodei-artifacts/releases> as `hodei-artifacts-api-<version>-<target>.tar.gz` plus a `SHA256SUMS` file; for a release set `SUMS=SHA256SUMS` before the block (same `sha256sum` format as the `.tar.gz.sha256` that [`scripts/package-release.sh`](scripts/package-release.sh) writes next to the archive). The latest published release (`v0.2.0`) predates the community quickstart and does **not** ship `community-quickstart.sh`: until a newer release is published, build the archive from a checkout with `scripts/package-release.sh` (it writes `dist/hodei-artifacts-api-<version>-<target>.tar.gz` and its `.sha256`) and run the block from `dist/`. [`tests/hsp241_community_quickstart.rs`](tests/hsp241_community_quickstart.rs) extracts this very block and runs it against the archive that script produces, without `cargo` in `PATH`.


- **Full Quickstart Guide:** [`docs/community/quickstart.md`](docs/community/quickstart.md) (or from a source checkout: `scripts/community-quickstart.sh run --archive dist/hodei-artifacts-api-<version>-<target>.tar.gz`)
- **Ecosystem User Guides:** [`docs/community/ecosystems.md`](docs/community/ecosystems.md) — [Maven 2](docs/community/ecosystems.md#maven-2-maven2) · [npm](docs/community/ecosystems.md#npm-npm) · [PyPI](docs/community/ecosystems.md#pypi-pypi) · [OCI](docs/community/ecosystems.md#oci-oci) · [Cargo](docs/community/ecosystems.md#cargo-cargo) · [APM](docs/community/ecosystems.md#apm-registry-apm) · [NuGet](docs/community/ecosystems.md#nuget-nuget) · [Go](docs/community/ecosystems.md#go-go) · [APT](docs/community/ecosystems.md#apt-apt) · [RPM / Yum](docs/community/ecosystems.md#rpm--yum-rpm) · [Helm-OCI](docs/community/ecosystems.md#helm-oci-oci--helm)

---

## The web console

The console is the interface of the service: the API serves it from its own origin, at the root (`/`), and the paths of the API keep their own answers. It is a build of static files that the service reads from a directory it is told about; the address the browser calls is runtime configuration (`[console] api_base_url`), so the same build serves every deployment.

Where the console is, in each way of deploying:

| Deployment | The console | How the service finds it |
| --- | --- | --- |
| Helm chart | The image ships it in `/app/web` | The chart sets `HODEI_CONSOLE__ROOT` (`console.root`, enabled by default) |
| OCI image | The image ships it in `/app/web` | Set `HODEI_CONSOLE__ROOT=/app/web` |
| [`scripts/install.sh`](scripts/install.sh) | The archive ships it in `web/`; the installer copies it to `../share/hodei-artifacts/console` next to the binaries | The installer writes `[console] root` in the configuration it initialises; a configuration of your own needs `export HODEI_CONSOLE__ROOT="<that directory>"` |
| A checkout | `scripts/build-console.sh web` | `HODEI_CONSOLE__ROOT="$PWD/web"` |

The console asks the service what the principal may do: it never invents a role, and the service stays the authority. A deployment that declares a console root whose directory is not there refuses to start, because a deployment that asks for the console and does not get it is worse than one that says it has none.

---

## Why hodei-artifacts?

- **Fail-closed security by default:** Admin surface (`/api/v1` IAM, policies, schemas, playground) is closed by default (`admin_api_enabled = false`); business routes require verified Bearer JWTs and per-repository Cedar ABAC policies.
- **Content-addressed & auditable:** SHA-256 deduplicated blob hub (`hodei-hub` with local CAS or S3-compatible backend), security audit log, and an HTTP scrub endpoint.
- **10 package ecosystems in one binary:** Native protocol surfaces for `raw`, `oci`, `maven2`, `npm`, `pypi`, `cargo`, `go`, `nuget`, `apt`, and `rpm` (plus Helm charts over OCI), without JVM or GC overhead.
- **Strict public URL governance:** `public_base_url` and `trusted_proxies` are controlled strictly by configuration, never by untrusted `Host` or `X-Forwarded-*` headers.

> **Production Security Rule:** The service does not terminate TLS itself: always put it behind a TLS-terminating reverse proxy and declare the public URL (`public_base_url = "https://..."`; see [`docs/community/configuration.md`](docs/community/configuration.md)) and keep signature/checksum verification enabled (GPG for APT/RPM, digests/signatures for OCI and Helm-OCI, SRI `integrity` for npm, SHA-1/SHA-256 for Maven and PyPI). Local `http://127.0.0.1` examples are strictly scoped to offline development/lab environments.

---

## Capabilities Matrix (`GET /api/v1/capabilities`)

Derived from [`RepositoryFormat::served()`](crates/hodei-catalog/src/model.rs), [`RepositoryFormat::serves_modes()`](crates/hodei-catalog/src/model.rs), and [`conformance.rs`](crates/hodei-catalog/src/conformance.rs):

| Format | `hosted` | `proxy` | `group` | HTTP Route Prefix |
| --- | --- | --- | --- | --- |
| `raw` | Yes | Yes | Yes | `/repository/{repo}/...` |
| `oci` | Yes | Yes | Yes | `/v2/{repo}/...` |
| `maven2` | Yes | Yes | Yes | `/repository/{repo}/...` |
| `npm` | Yes | Yes | Yes | `/npm/{repo}/...` |
| `pypi` | Yes | Yes | Yes | `/pypi/{repo}/...` |
| `cargo` | Yes | Yes | Yes | `/cargo/{repo}/...` |
| `go` | Yes | Yes | Yes | `/go/{repo}/...` |
| `nuget` | Yes | Yes | Yes | `/nuget/{repo}/...` |
| `apt` | Yes | Yes | Yes | `/apt/{repo}/...` |
| `rpm` | Yes | Yes | Yes | `/yum/{repo}/...` |
| `terraform` | Yes | Yes | No | `/terraform/{repo}/...` |
| `conan` | Yes | Yes | Yes | `/conan/{repo}/...` |
| `galaxy` | Yes | Yes | Yes | `/galaxy/{repo}/...` collections API v3; the group composes its members and every collection version belongs to the member that declares it (see [`docs/community/galaxy-group.md`](docs/community/galaxy-group.md)) |
| `apm` | Yes | Yes | Yes | `/apm/{repo}/...` |
| `helm` | Yes | Yes | Yes | `/helm/{repo}/...` classic `index.yaml` (hosted derived index via `PUT /helm/{repo}/...` and proxy mirror with egress/digest/.prov verification & offline cache; the group composes both into one index whose chart versions each belong to one member, never publishes; no classic `helm push`); Helm OCI keeps riding `oci` (`/v2/`) |
| `hf` | Yes | Yes | No | `/hf/{repo}/...` hub dialect: the hosted modality ingests models with the real `hf` client (`hf upload` publishes, `hf download --revision <commit>` resolves the same bytes) and the seeded read-only content keeps being served by the same dialect; the proxy of models resolves a revision against the upstream hub and pins the commit it resolves to (see [`docs/community/hf-hosted.md`](docs/community/hf-hosted.md)) |

The [MCP descriptor subregistry](docs/community/mcp-registry.md) offers protocol-only discovery of `server.json` (MCP Registry v0.1); it runs no server and claims no official publisher authentication, and its publication profile is closed: the descriptor is composed of controlled values and reference slots, and anything else is refused before anything is written.

APM Registry HTTP API v1 is an experimental dialect, served hosted, proxy and group. Its immutable ZIP packages use the existing CAS and are validated without executing their contents; the proxy resolves the versions document and the archive against the declared upstream and keeps the digest and the origin of what it downloaded; the group composes the members of the account and every version belongs to the first member that declares it, served with its digest and from its own origin, and the group never publishes.

---

## Security & Operations

- **Configuration reference:** [`docs/community/configuration.md`](docs/community/configuration.md) · **Operations:** [`docs/community/operations.md`](docs/community/operations.md) · **Release notes template:** [`docs/community/release-notes-template.md`](docs/community/release-notes-template.md)
- **Admin surface:** [`docs/security/admin-surface.md`](docs/security/admin-surface.md) and [`docs/security/production-auth.md`](docs/security/production-auth.md)
- **Repository access & audit events:** [`docs/security/repository-read.md`](docs/security/repository-read.md) and [`docs/security/audit-events.md`](docs/security/audit-events.md)
- **Backup & restore:** Dgraph and S3 bucket backups; the `hodei-recovery` tool was retired in HSP-314 F4 (history in [`uat/UAT-OPERATIONS.md`](uat/UAT-OPERATIONS.md#recovery--copia-restauración-scrub-y-reparación))
- **Upgrade & release packaging:** [`scripts/package-release.sh`](scripts/package-release.sh) and [`docs/community/ecosystems.md`](docs/community/ecosystems.md#3-operaciones-copia-de-seguridad-restauración-y-actualización)
- **Architecture & Security overview:** [`docs/architecture.md`](docs/architecture.md), [`docs/security.md`](docs/security.md)

---

## Development & Contributing

```bash
# Build workspace
cargo build --workspace

# Run affected tests (day-to-day gate)
./scripts/test-affected.sh

# Run API server from source
cargo run --bin hodei-artifacts-api
```

- **Local CI:** [`pipeline.kts`](pipeline.kts) (PipelineK) and [`docs/ci-strategy.md`](docs/ci-strategy.md)
- **Testing organization (superseded, historical):** [`docs/testing-organization.md`](docs/testing-organization.md)
- **UAT contracts:** [`uat/README.md`](uat/README.md), [`uat/UAT-FORMATS.md`](uat/UAT-FORMATS.md)

### Workspace Architecture

The active Rust workspace in [`Cargo.toml`](Cargo.toml) contains 24 members (23 crates under `crates/` plus the root API crate `.`). The previous-generation crates that used to be excluded were removed (see [ARCHITECTURE_STATUS.md](ARCHITECTURE_STATUS.md)).

- `.` — `hodei-artifacts-api` (Axum HTTP API, router, handlers, bootstrap)
- `crates/kernel` — Shared kernel: HRN v2, domain primitives, ports
- `crates/hodei-iam` — Identity & Access Management
- `crates/hodei-policies` — Cedar policy engine: schema, validation, evaluation
- `crates/hodei-evidence` — Evidence domain & verification
- `crates/hodei-evidence-storage` — Dgraph storage for evidence
- `crates/hodei-trust-policy` — Trust policy & promotion gates
- `crates/hodei-trust-policy-storage` — Dgraph storage for trust policies
- `crates/hodei-risk` — Risk facts & evaluation
- `crates/hodei-risk-storage` — Dgraph storage for risk facts
- `crates/hodei-reachability` — Reachability & lineage analysis
- `crates/hodei-reactive` — Reactive event & lifecycle coordination
- `crates/hodei-hub` — Content-addressed blob hub & integrity
- `crates/hodei-hub-s3` — S3-compatible blob store adapter
- `crates/hodei-catalog` — Repository catalog, conformance matrix, proxy/group rules
- `crates/hodei-catalog-storage` — Dgraph storage for the catalog
- `crates/hodei-audit` — Security audit event log
- `crates/hodei-investigator` — Supply-chain investigation engine
- `crates/hodei-investigator-storage` — Dgraph storage for investigations
- `crates/hodei-simulation` — Policy/graph simulation
- `crates/hodei-simulation-storage` — Dgraph storage for simulations
- `crates/hodei-counterfactual` — Counterfactual policy evaluation
- `crates/hodei-spike-ladybug` — Graph storage spike
- `crates/hodei-graph-client` — Graph query client

## License

MIT — see [LICENSE](LICENSE).

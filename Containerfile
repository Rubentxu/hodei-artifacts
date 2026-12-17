# Reproducible, non-root, read-only-rootfs-compatible OCI image for hodei-artifacts-api.
#
# Build context is expected to be a clean staging directory containing:
#   bin/hodei-artifacts-api
#   config/default.toml
#   config/release.toml
#   config/dgraph.toml
#   web/index.html
#   web/assets/...
#
# Use `scripts/package-oci.sh` to build reproducibly with SOURCE_DATE_EPOCH.

# The base is pinned by digest, never by its floating tag: a tag resolves
# to whatever Debian published on the build day, so two builds of one
# commit could differ in the base layer alone. The digest is the
# multi-arch index of debian:bookworm-slim (created 2026-11-23, pinned
# 2026-12-17), so `podman build --platform` still selects the
# per-architecture manifest. Rotate it as a conscious release step:
#   skopeo inspect docker://docker.io/library/debian:bookworm-slim
# take the Digest, replace it below in both stages, rebuild, and record
# the new image digest. If the ca-certificates version in the certs
# stage has left the repository by then, the build fails closed instead
# of silently drifting: bump that version in the same step.
FROM docker.io/library/debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS certs

# The slim base ships no CA bundle, and the binary needs the system
# trust store at runtime: the egress client speaks TLS through
# native-tls/OpenSSL and the S3 client through rustls with native
# roots, and both read /etc/ssl/certs/ca-certificates.crt. The bundle
# is produced here from one exactly pinned package version and copied
# into the final stage, so no apt index of the build day can enter the
# shipped image. The version is pinned for the same reason as the
# base digest: its content, not its resolution day, is the input.
RUN apt-get update -qq \
    && apt-get install -y --no-install-recommends "ca-certificates=20250419~deb12u2" \
    && rm -rf /var/lib/apt/lists/* /var/cache/apt/archives/*

FROM docker.io/library/debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e

ARG VERSION=0.2.0
ARG VCS_REF=unknown
ARG BUILD_DATE=1970-01-01T00:00:00Z

LABEL org.opencontainers.image.title="hodei-artifacts-api" \
      org.opencontainers.image.description="Hodei Artifacts Graph-First API" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${VCS_REF}" \
      org.opencontainers.image.created="${BUILD_DATE}" \
      org.opencontainers.image.licenses="MIT"

# The revision the image publishes as its OCI label is the same commit the
# process inside declares as its own build: one origin, two surfaces. The
# conformance receipts name builds by this very SHA, so the identity a
# deployment answers with and the identity the image carries can only be
# compared exactly. An explicit override of the variable from the outside
# wins, as it should: what is configured is said by whoever configures it.
ENV HODEI_DEPLOYMENT_COMMIT=${VCS_REF}

COPY --from=certs --chmod=0644 /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt

RUN groupadd --gid 10001 --system hodei \
    && useradd --uid 10001 --gid 10001 --system --home-dir /app --shell /usr/sbin/nologin hodei \
    && mkdir -p /app/bin /app/config /app/data /app/web \
    && chown 0:0 /app /app/bin /app/config /app/web \
    && chmod 0755 /app /app/bin /app/config /app/web \
    && chown 10001:10001 /app/data \
    && chmod 0750 /app/data

COPY --chown=0:0 --chmod=0755 bin/hodei-artifacts-api /app/bin/hodei-artifacts-api
COPY --chown=0:0 --chmod=0644 config/ /app/config/

# The console of the service travels with the service.
#
# The image is how a deployment installs the service, and a deployment
# that installs the service expects the interface of the service too. The
# build carries no address of an API: the service writes the address it
# was given into the document that opens the console, at runtime.
COPY --chown=0:0 --chmod=0644 web/ /app/web/
# The --chmod above reaches the directories the copy creates: the assets
# subdirectory ends up 0644, unreachable for the runtime user, and every
# bundle file answers 404 (HSP-493.7). Directories get the traverse bit
# back; regular files keep their mode.
RUN chmod -R a+rX /app/web

WORKDIR /app

ENV RUN_MODE=dgraph

# The console is served by the service itself, from the same origin as the
# API. The declaration is here so that an installation of the image offers
# the console without a configuration of its own; a deployment that serves
# the console somewhere else overrides it.
ENV HODEI_CONSOLE__ROOT=/app/web

EXPOSE 3000

USER 10001:10001

ENTRYPOINT ["/app/bin/hodei-artifacts-api"]

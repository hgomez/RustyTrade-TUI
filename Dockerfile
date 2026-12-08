# Multi-stage build for RustyTrade TUI (linux/amd64 + linux/arm64).
#
# Both stages use the same pinned debian:13-slim base: the builder compiles
# against the glibc shipped there and the runtime image carries the same
# glibc, so the binary never sees a newer glibc than its runtime provides.
# The runtime layer installs ca-certificates (the Yahoo HTTPS endpoints) and
# OpenSSL 3.x, which reqwest's native-tls backend links against — the same
# runtime dependency as the `.deb` Depends in the release workflow.
#
# The base image is pinned by digest of the debian:13-slim manifest list
# (amd64 + arm64) so a moved tag cannot poison the build; bump deliberately
# with `skopeo inspect --raw docker://debian:13-slim | sha256sum`.

FROM debian:13-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS build
# debian:13-slim, pinned 2026-12-02

# Rust 1.100 via rustup-init, verified against pinned SHA-256 checksums
# (never pipe a remote script to a shell). Same values as the
# `build-linux` job of .github/workflows/release.yml — bump both together;
# they are the current release of
# https://static.rust-lang.org/rustup/dist/<triple>/rustup-init.
ARG RUSTUP_INIT_SHA256_X86_64_UNKNOWN_LINUX_GNU=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
ARG RUSTUP_INIT_SHA256_AARCH64_UNKNOWN_LINUX_GNU=9f608c142e0e38a78957d0661ba1dfaf0b6fb37184cfaa4b9a0aa57af6184282

# BuildKit sets TARGETARCH (amd64 | arm64) on the pulling platform.
ARG TARGETARCH

# Native build dependencies: libssl-dev + pkg-config for reqwest's
# native-tls backend (openssl-sys), plus ca-certificates for curl and
# cargo's git/HTTPS fetches.
RUN apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      build-essential ca-certificates curl pkg-config libssl-dev && \
    rm -rf /var/lib/apt/lists/*

ENV CARGO_HOME=/usr/local/cargo \
    RUSTUP_HOME=/usr/local/rustup \
    PATH=/usr/local/cargo/bin:$PATH

RUN case "${TARGETARCH}" in \
      amd64) triple=x86_64-unknown-linux-gnu; \
             sha=${RUSTUP_INIT_SHA256_X86_64_UNKNOWN_LINUX_GNU} ;; \
      arm64) triple=aarch64-unknown-linux-gnu; \
             sha=${RUSTUP_INIT_SHA256_AARCH64_UNKNOWN_LINUX_GNU} ;; \
      *) echo "unsupported architecture: ${TARGETARCH}" >&2; exit 1 ;; \
    esac && \
    curl --proto '=https' --tlsv1.2 -fsSL \
      "https://static.rust-lang.org/rustup/dist/${triple}/rustup-init" \
      -o /tmp/rustup-init && \
    echo "${sha}  /tmp/rustup-init" | sha256sum -c - && \
    chmod +x /tmp/rustup-init && \
    /tmp/rustup-init -y --profile minimal --default-toolchain 1.100 && \
    rm /tmp/rustup-init

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src

# --locked: build exactly the committed Cargo.lock. Registry/git/target live
# on cache mounts so rebuilds only recompile what changed.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked && \
    cp /build/target/release/rustytrade /usr/local/bin/rustytrade

FROM debian:13-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
# debian:13-slim, pinned 2026-12-02

# ca-certificates for the Yahoo HTTPS endpoints; the `openssl` package pulls
# in the OpenSSL 3.x shared libraries reqwest's native-tls backend links
# against (identical runtime dependency to the .deb Depends list).
RUN apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates openssl && \
    rm -rf /var/lib/apt/lists/*

COPY --from=build /usr/local/bin/rustytrade /usr/bin/rustytrade

# The tickers list is persisted to tickers.yaml in the working directory
# (saved on quit with `q`); run the container with a volume on /data so the
# list survives restarts: docker run -it --rm -v rustytrade-data:/data ...
WORKDIR /data
RUN useradd --uid 1000 --create-home --shell /usr/sbin/nologin rustytrade && \
    mkdir -p /data && chown rustytrade:rustytrade /data
USER rustytrade

LABEL org.opencontainers.image.title="RustyTrade TUI" \
      org.opencontainers.image.description="Terminal stock quote viewer (Ratatui TUI, Yahoo Finance data)" \
      org.opencontainers.image.licenses="GPL-3.0-only" \
      org.opencontainers.image.source="https://github.com/hgomez/RustyTrade-TUI"

ENTRYPOINT ["/usr/bin/rustytrade"]

FROM rust:1-bookworm AS builder

WORKDIR /app

# Songbird links against system Opus and reqwest uses OpenSSL on Linux.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        libopus-dev \
        libssl-dev \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

# Build with BuildKit cache mounts for the cargo registry and target dir.
# These persist on the host across builds, so even when Docker's layer cache
# is cold or evicted (e.g. Docker 29 + containerd image store), crates are
# not re-downloaded and dependencies are not recompiled — a source change
# only recompiles the fambot crate itself.
# Note: mount only .../registry — /usr/local/cargo itself holds the cargo
# binary in the rust image and must not be shadowed by the mount.
COPY Cargo.toml Cargo.lock ./
COPY assets ./assets
COPY src ./src
# COPY can preserve file mtimes older than what the previous build recorded
# in the cache; touch the sources so cargo always rebuilds the fambot crate.
# The binary is copied out of the mounted target dir into the layer
# filesystem, since COPY --from cannot see cache mounts.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    find src -type f -exec touch {} + \
    && cargo build --locked --release \
    && cp /app/target/release/fambot /usr/local/bin/fambot

FROM debian:bookworm-slim AS runtime

ARG YT_DLP_VERSION=2026.12.12
# bgutil PO-token provider plugin. Must match the version of the sidecar server
# image (brainicism/bgutil-ytdlp-pot-provider) running next to this container;
# yt-dlp reaches it via YTDLP_EXTRACTOR_ARGS (youtubepot-bgutilhttp:base_url=...).
ARG BGUTIL_POT_VERSION=2.0.2

ENV HOME=/home/fambot \
    DENO_NO_UPDATE_CHECK=1 \
    DENO_NO_PROMPT=1 \
    YTDLP_CACHE_DIR=/cache

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        ffmpeg \
        libopus0 \
        libssl3 \
        passwd \
        python3 \
        python3-venv \
        unzip \
    && rm -rf /var/lib/apt/lists/* \
    && python3 -m venv /opt/yt-dlp \
    && /opt/yt-dlp/bin/pip install --no-cache-dir \
        "yt-dlp==${YT_DLP_VERSION}" \
        yt-dlp-ejs \
        "bgutil-ytdlp-pot-provider==${BGUTIL_POT_VERSION}" \
    && ln -s /opt/yt-dlp/bin/yt-dlp /usr/local/bin/yt-dlp \
    && curl -fsSL https://deno.land/install.sh | DENO_INSTALL=/usr/local sh \
    && yt-dlp --version \
    && deno --version \
    && groupadd --system --gid 10001 fambot \
    && useradd --system --uid 10001 --gid fambot --create-home --home-dir /home/fambot fambot

WORKDIR /app

# Local audio cache directory (see src/cache.rs): created in the image so an
# unmounted container still caches under /cache. Bind-mount storage over it to
# persist the cache across container recreation — on ZimaOS, follow the
# app-data convention and map /DATA/AppData/fambot/cache to /cache, making the
# host folder writable by the fambot uid (10001):
#   sudo mkdir -p /DATA/AppData/fambot/cache
#   sudo chown -R 10001:10001 /DATA/AppData/fambot
RUN install -d -m 755 -o fambot -g fambot /cache

COPY --from=builder /usr/local/bin/fambot /usr/local/bin/fambot

USER fambot

ENTRYPOINT ["/usr/local/bin/fambot"]
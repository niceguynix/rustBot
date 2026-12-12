FROM rust:1.85-bookworm AS builder

WORKDIR /app

# Songbird links against system Opus and reqwest uses OpenSSL on Linux.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        libopus-dev \
        libssl-dev \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --locked --release

FROM debian:bookworm-slim AS runtime

ARG YT_DLP_VERSION=2026.12.06

ENV HOME=/home/fambot \
    DENO_NO_UPDATE_CHECK=1 \
    DENO_NO_PROMPT=1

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
    && ln -s /opt/yt-dlp/bin/yt-dlp /usr/local/bin/yt-dlp \
    && curl -fsSL https://deno.land/install.sh | DENO_INSTALL=/usr/local sh \
    && yt-dlp --version \
    && deno --version \
    && groupadd --system --gid 10001 fambot \
    && useradd --system --uid 10001 --gid fambot --create-home --home-dir /home/fambot fambot

WORKDIR /app

COPY --from=builder /app/target/release/fambot /usr/local/bin/fambot

USER fambot

ENTRYPOINT ["/usr/local/bin/fambot"]

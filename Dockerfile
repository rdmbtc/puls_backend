# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    cmake \
    clang \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY rust/agent-chat-helpers-rs ./rust/agent-chat-helpers-rs
COPY rust/agent-reputation-rs ./rust/agent-reputation-rs
COPY rust/bazaar-rs ./rust/bazaar-rs
COPY rust/kelly-wasm-rs ./rust/kelly-wasm-rs
COPY rust/payments-rs ./rust/payments-rs
COPY rust/streaming-agent-rs ./rust/streaming-agent-rs
COPY rust/app ./rust/app

RUN cargo build --release --manifest-path rust/app/Cargo.toml

FROM node:22-bookworm-slim AS morse_runtime

RUN npm install -g @arcadiasystems/morse-cli \
    && npm cache clean --force

FROM debian:bookworm-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 10001 puls

WORKDIR /opt/puls-backend

COPY --from=morse_runtime /usr/local/bin/node /usr/local/bin/node
COPY --from=morse_runtime /usr/local/lib/node_modules /usr/local/lib/node_modules
RUN printf '#!/bin/sh\nexec /usr/local/bin/node /usr/local/lib/node_modules/@arcadiasystems/morse-cli/dist/index.js "$@"\n' > /usr/local/bin/morse \
    && chmod +x /usr/local/bin/morse

COPY --from=builder /app/rust/app/target/release/server /usr/local/bin/puls-server
COPY start.sh /opt/puls-backend/start.sh
RUN chmod +x /usr/local/bin/puls-server /opt/puls-backend/start.sh

USER puls

ENV PORT=3000 \
    RUST_LOG=info

EXPOSE 3000

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${PORT}/api/health" || exit 1

ENTRYPOINT ["/usr/local/bin/puls-server"]

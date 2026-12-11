# Build context: repository root
# docker build -f examples/meet/server/Dockerfile -t seameet-server .

FROM rust:1.99.0-bookworm AS builder

WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
COPY examples/meet/ examples/meet/

RUN cargo build --release --locked -p meet --features s3

# ---

FROM debian:bookworm-20251117-slim

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --user-group --home-dir /var/lib/meet --create-home meet

COPY --from=builder /build/target/release/meet /usr/local/bin/meet

WORKDIR /var/lib/meet
USER 10001:10001

EXPOSE 3001/tcp
EXPOSE 3002/tcp
EXPOSE 10000/udp

ENV RUST_LOG=meet=info,seameet=info,tower_http=info,str0m=warn,str0m::rtp_=error

HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -fsS http://127.0.0.1:3002/healthz || exit 1

# Production note: this image listens on plain ws://0.0.0.0:3001. Terminate
# TLS upstream (nginx, Caddy, ALB, …) and forward to this container.
#
# No authentication mode is set here on purpose: the server exits at startup
# until SEAMEET_AUTH_TOKEN, the JWKS variables or, for a local test only,
# SEAMEET_ALLOW_UNAUTHENTICATED=true is passed to the container.

CMD ["meet"]

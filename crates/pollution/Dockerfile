# syntax=docker/dockerfile:1
# Multi-arch OCI image for both Docker (`docker build` / `docker run`) and
# Apple Container (`container build` / `container run`).
# Build from source so builds work without a prebuilt binary in the context.

FROM rust:1.89-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM alpine:3.21
RUN apk add --no-cache ca-certificates \
    && addgroup -S app \
    && adduser -S -G app -h /home/app app
COPY --from=builder /src/target/release/hkpollution /usr/local/bin/hkpollution
COPY LICENSE /LICENSE
# Set MCP_API_KEY (or POLLUTION_MCP_API_KEY) when running `serve` on 0.0.0.0;
# non-loopback binds refuse to start without an API key unless MCP_ALLOW_UNAUTHENTICATED=1 is set.
ENV HOME=/home/app \
    MCP_HOST=0.0.0.0 \
    MCP_PORT=8080
USER app
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/hkpollution"]
CMD ["--help"]

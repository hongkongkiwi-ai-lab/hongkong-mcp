# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --locked --release --bin hkchinabus

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 app
COPY --from=build /src/target/release/hkchinabus /usr/local/bin/hkchinabus
ENV MCP_HOST=0.0.0.0
ENV MCP_PORT=8080
EXPOSE 8080
USER app
ENTRYPOINT ["hkchinabus"]
CMD ["--help"]

# syntax=docker/dockerfile:1
FROM rust:1.89-bookworm AS build
WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 hklcsd

COPY --from=build /src/target/release/hklcsd /usr/local/bin/hklcsd
COPY --from=build /src/target/release/hklcsd-mcp /usr/local/bin/hklcsd-mcp

ENV HOME=/home/hklcsd
ENV HK_LCSD_MCP_HOST=0.0.0.0
ENV HK_LCSD_MCP_PORT=8791

USER hklcsd
EXPOSE 8791

ENTRYPOINT ["hklcsd"]
# Default to Streamable HTTP MCP (/mcp + /health) for Docker and Apple Container.
# Override for CLI or stdio:
#   docker run --rm hklcsd pools --open
#   docker run --rm -i hklcsd mcp
CMD ["mcp", "--host", "0.0.0.0", "--port", "8791"]

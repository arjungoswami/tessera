# syntax=docker/dockerfile:1
#
# Two images:
#   service  the Tessera service (`tessera`) and the Fedwire simulator (`fedsim`)
#   demo     the service plus a local chain (anvil) with the vault deployed;
#            `docker compose up demo` runs it with the dashboard
#
# Build one with: docker build --target service -t tessera .

FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY migrations ./migrations
COPY data ./data
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p api -p fedsim \
 && cp target/release/tessera target/release/fedsim /usr/local/bin/

FROM debian:bookworm-slim AS service
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home --uid 10001 tessera
COPY --from=build /usr/local/bin/tessera /usr/local/bin/fedsim /usr/local/bin/
WORKDIR /app
COPY data ./data
USER tessera
# Listen on all interfaces inside the container. Publish the port to
# 127.0.0.1 only unless the service sits behind TLS.
ENV TESSERA_ADDR=0.0.0.0:8080
EXPOSE 8080
CMD ["tessera"]

FROM service AS demo
USER root
RUN apt-get update \
 && apt-get install -y --no-install-recommends curl jq \
 && rm -rf /var/lib/apt/lists/*
COPY --from=ghcr.io/foundry-rs/foundry:v1.5.1 \
     /usr/local/bin/anvil /usr/local/bin/forge /usr/local/bin/cast /usr/local/bin/
COPY --chown=tessera contracts ./contracts
COPY docker/demo.sh ./demo.sh
USER tessera
# Compile the contracts now so the demo starts without downloading solc.
RUN cd contracts && forge build
CMD ["./demo.sh"]

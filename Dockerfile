# Rivet's container image: the `rivet` binary plus git, run by
# deploy/fly/start.sh. Built by `fly deploy` (docs/fly.md)
# or `docker build` (docs/self-hosting.md).

FROM rust:1.101.0-slim-trixie@sha256:80ef3a39857119e38e07dec5b547e64e0834a0454a94786fd3b4addf82d18f97 AS build
WORKDIR /src
COPY . .
# Build with the toolchain baked into the image, without the components
# rust-toolchain.toml asks for (rustfmt, clippy), which a release build
# doesn't need.
ENV RUSTUP_TOOLCHAIN=1.97.0
RUN cargo build --release --locked -p rivet-cli

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --home-dir /data --shell /usr/sbin/nologin rivet
COPY --from=build /src/target/release/rivet /usr/local/bin/rivet
COPY deploy/fly/start.sh /usr/local/bin/rivet-start
COPY deploy/fly/rivet-cmd.sh /usr/local/bin/rivet-cmd
EXPOSE 8080
CMD ["/usr/local/bin/rivet-start"]

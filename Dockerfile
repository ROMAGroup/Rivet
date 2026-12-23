# Rivet's container image: the `rivet` binary plus git, run by
# deploy/fly/start.sh. Built by `fly deploy` (docs/fly.md)
# or `docker build` (docs/self-hosting.md).

FROM rust:1.97.0-slim-trixie@sha256:686a437ead83701e8f871e66e838c3ec55f46b5fc235b025756396ac823bdc51 AS build
WORKDIR /src
COPY . .
# Build with the toolchain baked into the image, without the components
# rust-toolchain.toml asks for (rustfmt, clippy), which a release build
# doesn't need.
ENV RUSTUP_TOOLCHAIN=1.97.0
RUN cargo build --release --locked -p rivet-cli

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --home-dir /data --shell /usr/sbin/nologin rivet
COPY --from=build /src/target/release/rivet /usr/local/bin/rivet
COPY deploy/fly/start.sh /usr/local/bin/rivet-start
COPY deploy/fly/rivet-cmd.sh /usr/local/bin/rivet-cmd
EXPOSE 8080
CMD ["/usr/local/bin/rivet-start"]

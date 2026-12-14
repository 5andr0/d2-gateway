FROM rust:1.99.1-trixie AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src/ src/
RUN cargo build --locked --release --bin d2-gateway

FROM debian:trixie-slim
RUN install -d -o 10001 -g 10001 -m 0700 /var/lib/d2-gateway
COPY --from=build /build/target/release/d2-gateway /usr/local/bin/d2-gateway
COPY --chmod=755 docker/entrypoint.sh /usr/local/bin/gateway-entrypoint
COPY LICENSE NOTICE.md /usr/share/doc/d2-gateway/
USER 10001:10001
WORKDIR /var/lib/d2-gateway
ENTRYPOINT ["/usr/local/bin/gateway-entrypoint"]

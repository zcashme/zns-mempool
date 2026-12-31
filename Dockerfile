# Build stage
FROM rust:1.97-bookworm AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --locked --release

# Runtime stage
FROM debian:bookworm-slim
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /app/target/release/zns-mempool /usr/local/bin/zns-mempool
# Holds the viewing keys and zecd's database. Mount it to avoid a rescan on every new container.
ENV DATA_DIR=/data
VOLUME /data
ENTRYPOINT ["/usr/local/bin/zns-mempool"]

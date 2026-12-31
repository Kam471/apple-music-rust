FROM rust:1.90-slim AS builder
WORKDIR /app
COPY . .
RUN cargo build --release -p am-connect-relay

FROM debian:bookworm-slim
RUN useradd -r -s /bin/false relay
COPY --from=builder /app/target/release/am-connect-relay /usr/local/bin/am-connect-relay
USER relay
EXPOSE 8787
ENV AM_RELAY_LISTEN=0.0.0.0:8787
ENTRYPOINT ["/usr/local/bin/am-connect-relay"]

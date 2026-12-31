# Self-Hosting `am-connect-relay`

`am-connect-relay` is a lightweight WebSocket relay server that lets your `apple-music-rust` devices discover and control each other over the internet (when not on the same Wi-Fi).

All playback states, queues, and commands are **end-to-end encrypted** between your devices using X25519 + ChaCha20-Poly1305. The relay only routes messages by opaque room tag and device ID.

## Run Locally / on a VPS

```bash
cargo build --release -p am-connect-relay
./target/release/am-connect-relay --listen 0.0.0.0:8787
```

Or via environment variable:

```bash
AM_RELAY_LISTEN=0.0.0.0:8787 ./target/release/am-connect-relay
```

Put it behind Caddy, Nginx, or Cloudflare Tunnel to serve `wss://connect.yourdomain.com/` with TLS, then paste that URL into **Settings → Integrations → Connect → Relay URL** in `apple-music-rust`.

# CECVol

Rust HTTP server controlling an LG webOS TV (LG IP Control over TCP `9761` with AES-128-CBC + Wake-on-LAN), with an embedded web remote (`src/index.html`), Google Home Cloud-to-Cloud OAuth 2.0 + fulfillment, optional remote host Wake/Sleep/Game Mode control (`/host/*`), and a legacy WearOS app (`wearos/`). See [README.md](./README.md) and `src/bin/cecvol.rs` for build and CLI usage.

## Architecture & Conventions

- **Auth boundary:** `/`, `/fulfillment`, `/oauth/authorize`, and `/host/*` assume a reverse proxy handles authentication (forwarding `Remote-Email` / `Remote-User`). `/oauth/token` and `/google/fulfillment` are public and self-authenticated (client credentials / HMAC-SHA256 Bearer tokens).
- **`.local` resolution:** `src/lgip.rs` talks directly to `/run/avahi-daemon/socket` to avoid glibc/nscd stalls when the TV is asleep.
- **Verification:** Run `cargo test` (uses `FakeTV` and mock HTTP servers; no hardware needed).
- **Public repo:** Keep hostnames, labels, and examples generic—do not reference personal hostnames.

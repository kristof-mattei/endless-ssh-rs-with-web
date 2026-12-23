# endless-ssh-rs-with-web

An SSH honeypot that traps scanners by slowly, but endlessly feeding them random data.

Inspired by [endless-ssh](https://github.com/skeeto/endlessh), rewritten in Rust with a PostgreSQL/TimescaleDB backend and a React frontend.

# Releases

Releases can be found [here](https://github.com/kristof-mattei/endless-ssh-rs-with-web/releases).

## How It Works

When an attacker connects to the SSH tarpit port, the server never completes the SSH handshake. Instead, it sends a slow trickle of random banner lines indefinitely, wasting the attacker's time and resources. All connections are logged with geolocation data (via MaxMind GeoLite2) and stored in a time-series database for visualization.

The web dashboard shows:

- A live world map with attacker locations
- A real-time event feed of connections and disconnections
- Aggregate statistics (total connections, bytes sent, time wasted)
- Historical charts with selectable time ranges

## Requirements

- Rust, at the version in `rust-toolchain.toml`
- Node.js, at the version in `engines.node` of `package.json`
- pnpm, at the version in `packageManager` of `package.json`
- PostgreSQL 18 + TimescaleDB
- Docker / Docker Compose (optional, for local development)

## Getting Started

**1. Start the database**

```bash
docker compose up --detach
```

**2. Build the frontend**

```bash
pnpm run build
```

**3. Build and run the backend**

```bash
SQLX_OFFLINE=true cargo run --release --package endless-ssh-rs-with-web
```

The web dashboard is served on `127.0.0.1:3000` by default. The SSH honeypot listens on `[::]:2223` (all interfaces, both families) by default, a tarpit wants traffic.

## Configuration

A flag overrides its environment variable.

| Flag                      | Environment variable  | Default                              | Description                                                          |
| ------------------------- | --------------------- | ------------------------------------ | -------------------------------------------------------------------- |
| `-d`, `--delay`           | `DELAY`               | `10s`                                | Delay between messages (`10s`, `500ms`)                              |
| `-l`, `--max-line-length` | `MAX_LINE_LENGTH`     | `32`                                 | Maximum banner line length in bytes, CRLF included (3-255)           |
| `-m`, `--max-clients`     | `MAX_CLIENTS`         | `64`                                 | Max concurrent connections                                           |
| `--ssh-listen-address`    | `SSH_LISTEN_ADDRESS`  | `[::]:2223`                          | SSH honeypot listen address                                          |
| `--http-listen-address`   | `HTTP_LISTEN_ADDRESS` | `127.0.0.1:3000`                     | HTTP listen address (dashboard and API)                              |
| `--database-url`          | `DATABASE_URL`        |                                      | PostgreSQL connection string                                         |
| `--maxmind-license-key`   | `MAXMIND_LICENSE_KEY` |                                      | MaxMind license key for GeoIP lookups (optional)                     |
| `--front-end-proxy`       | `FRONT_END_PROXY`     |                                      | Vite dev server to proxy the front end to, instead of serving `dist` |
|                           | `RUST_LOG`            | `INFO,endless_ssh_rs_with_web=TRACE` | Log filter                                                           |

## Docker

Multi-stage Docker builds produce a minimal scratch-based image. Multi-platform images (amd64, arm64) can be built with:

```bash
./build-all.sh
```

## Frontend Development

```bash
pnpm run dev       # Dev server with HMR
pnpm run build     # Production build
```

## Tech Stack

**Backend**: Rust, Axum, Tokio, SQLx, PostgreSQL, TimescaleDB, MaxMind GeoLite2

**Frontend**: React 19, TypeScript, Vite, Tailwind CSS, MapLibre GL, Recharts

## License

MIT, see [LICENSE](./LICENSE)

`SPDX-License-Identifier: MIT`

The favicon and the country-flag font glyphs are derived from [Twemoji](https://github.com/twitter/twemoji) (Copyright 2020 Twitter, Inc and other contributors), licensed [CC-BY 4.0](https://creativecommons.org/licenses/by/4.0/). The favicon uses [`1f36f.svg`](https://github.com/twitter/twemoji/blob/v14.0.2/assets/svg/1f36f.svg), the flags come from [country-flag-emoji-polyfill](https://github.com/talkjs/country-flag-emoji-polyfill).

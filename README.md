# Tomato Live: order dispatch and live tracking backend

Backend for a food delivery app: orders, payments, rider location pings, dispatch of ready orders to the nearest free rider, and live tracking for customers.
Built in Rust with Actix Web, PostgreSQL and Redis for the AccioJob India AI Open, Round 2.

**Live:** https://tomato.riteshbuilt.com (health check: [`/health`](https://tomato.riteshbuilt.com/health))

## Feature status

| Area | Status | Notes |
|---|---|---|
| Skeleton, config, one error format, `/health` | Done | Unknown routes and bad input return the same JSON error shape |
| Deployment (EC2, systemd, Cloudflare Tunnel) | Done | `deploy.sh` runs migrations, builds and restarts |
| M1 Auth and roles (JWT) | Done | Roles: customer, restaurant, rider, admin; role and ownership checks |
| Test hook `POST /api/eval/actors` | Done | Behind `EVAL_ENABLED` |
| M2 Order state machine + idempotent create | Planned | |
| M6 Payment webhook (signature, replay check) | Planned | |
| M3 Rider locations (Redis GEO, offline after 60 s) | Planned | |
| M4 Dispatch (nearest rider, 30 s offer, capacity) | Planned | |
| M5 Live tracking (SSE) + ETA | Planned | |
| M7 AI support (`/api/support/ask`) | Planned | |
| OpenAPI docs at `/docs` | Planned | |
| G1 Dispatch race tests | Planned | |
| G2 Simulator, bonus features | Not planned | Cut to protect the core features |

## Tech stack

Rust, Tokio, Actix Web 4, SQLx (PostgreSQL 16), Redis 7, jsonwebtoken, validator, thiserror, tracing.
Postgres and Redis run in Docker Compose. The app runs natively under systemd.

## Run locally

Needs: Rust (stable), Docker with Compose, and `sqlx-cli`.

```bash
cargo install sqlx-cli --no-default-features --features rustls,postgres

cp .env.example .env            # then set real passwords and secrets
docker compose up -d --wait     # Postgres + Redis
sqlx migrate run                # creates the tables
cargo run
curl localhost:8080/health      # {"postgres":"ok","redis":"ok","status":"ok"}
```

To reset the local database: `sqlx database reset -y`.

## Environment variables

See `.env.example`. Never commit `.env`.

| Variable | Used for |
|---|---|
| `HOST`, `PORT` | Where the server listens (`0.0.0.0`, `8080`) |
| `RUST_LOG` | Log level, e.g. `info` |
| `POSTGRES_USER`, `POSTGRES_PASSWORD`, `POSTGRES_DB` | Postgres container only (read by Docker Compose) |
| `DATABASE_URL` | App connection to Postgres |
| `REDIS_URL` | App connection to Redis |
| `DB_MAX_CONNECTIONS` | Postgres pool size (default 20) |
| `JWT_SECRET` | Signs access tokens. Generate with `openssl rand -hex 32` |
| `EVAL_ENABLED` | `true` turns on the test hooks under `/api/eval` |

Coming with later milestones: the payment webhook secret (`whsec_aiopen_r2_test` on the test deployment), the LLM provider key, and `EVAL_ADMIN_KEY`.

## Deployment

Production runs on one AWS EC2 instance:

- Postgres and Redis: `docker compose up -d` (ports bound to `127.0.0.1` only, `restart: unless-stopped`).
- App: built natively with `cargo build --release` and run by systemd (`deploy/tomato-live.service`, `Restart=always`).
- Public HTTPS: Cloudflare Tunnel from `tomato.riteshbuilt.com` to `localhost:8080`.

Redeploy with:

```bash
./deploy.sh   # git pull → start DBs → sqlx migrate run → build → restart → check /health
```

If a migration fails, the script stops and the old version keeps running.

## Test logins

There is no signup. Tokens come from the test hook, which must be enabled with `EVAL_ENABLED=true`:

```bash
curl -s -X POST https://tomato.riteshbuilt.com/api/eval/actors \
  -H 'Content-Type: application/json' \
  -d '{"riders":3,"restaurants":1,"customers":2,"near":{"lat":19.07,"lng":72.87},"rider_capacity":2}'
```

The response has an `id` and a `token` for each rider, restaurant and customer (riders also have `capacity`).
Send a token as `Authorization: Bearer <token>`. Tokens expire after 7 days.

Admin token: `GET /api/eval/admin-token` (also behind `EVAL_ENABLED`).

## API

| Method | Path | Status |
|---|---|---|
| GET | `/health` | Live |
| POST | `/api/eval/actors` | Live |
| GET | `/api/eval/admin-token` | Live |
| POST | `/api/orders` (needs `Idempotency-Key` header) | Planned |
| GET | `/api/orders/:id` | Planned |
| POST | `/api/orders/:id/status` | Planned |
| POST | `/api/payments/webhook` | Planned |
| POST | `/api/riders/:id/location` | Planned |
| GET | `/api/riders/:id/offers` | Planned |
| POST | `/api/riders/:id/offers/:offerId/accept` | Planned |
| GET | `/api/orders/:id/track` (SSE) | Planned |
| POST | `/api/support/ask` | Planned |

Full OpenAPI docs will be at `/docs`. The live tracking events will be documented here with M5.

### Errors

Every error, including unknown routes and invalid JSON, has the same shape:

```json
{ "error": { "code": "NOT_FOUND", "message": "route not found" } }
```

Codes: `VALIDATION_ERROR` (400), `UNAUTHORIZED` (401), `FORBIDDEN` (403), `NOT_FOUND` (404), conflict codes such as `ILLEGAL_TRANSITION` (409), `INTERNAL_ERROR` (500).
Internal errors are logged on the server, and the client only gets a generic message.

## Security notes

- The `/api/eval` hooks let anyone create users and get tokens. They exist because the graders' automated tests need them, and they are off unless `EVAL_ENABLED=true`. They will be turned off after 31 Jan.
- Tokens are stateless JWTs (no database check per request), so a token stays valid until it expires.
- In production, auth would use: signup and login with Argon2id password hashing or phone OTP, admin approval for riders and restaurants, admins created only by hand, short-lived access tokens with refresh tokens, and rate limiting on login.

## Architecture

See [ARCHITECTURE.md](ARCHITECTURE.md) for the diagram, data model and trade-offs.

## AI usage log

| Part | How AI was used | What I did |
|---|---|---|
| Planning | Discussed scope, tech stack (Rust vs Python), milestones and architecture | Made the final choices |
| `docker-compose.yml`, `.env.example` | Drafted by AI | Reviewed, ran and tested |
| `config.rs` | AI reviewed my code and listed problems | Wrote it and fixed the problems myself |
| `AppState` (Postgres pool, Redis, Actix setup) | AI explained the approach | Wrote the code |
| `AppError` | AI fixed my first version and explained the design | Reviewed and applied |
| `/health`, JSON 404 and extractor error handlers | AI explained how Actix routes errors | Wrote the code |
| `deploy.sh`, systemd unit | Drafted by AI | Set up EC2, swap, systemd and the Cloudflare Tunnel |
| Database schema | Drafted by AI | Reviewed; switched ids to UUIDv7 generated in Rust |
| JWT auth (`auth.rs`) | Drafted by AI | Reviewed and integrated |
| `/api/eval/actors` | Drafted by AI | Reviewed, integrated and tested every case |

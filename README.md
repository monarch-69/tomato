# Tomato Live: order dispatch and live tracking backend

Backend for a food delivery app in one city: customers place orders, a mock provider confirms payment with a signed webhook, restaurants prepare them, and when food is READY the nearest free rider gets an offer to accept within 30 seconds. Customers follow their order live (status, rider location, ETA) over Server-Sent Events.

Built in **Rust** (Actix Web, SQLx, PostgreSQL, Redis) for the AccioJob India AI Open, Round 2.

- **Live:** https://tomato.riteshbuilt.com · health: [`/health`](https://tomato.riteshbuilt.com/health)
- **API docs (OpenAPI):** [`/docs`](https://tomato.riteshbuilt.com/docs) · spec: [`/openapi.json`](https://tomato.riteshbuilt.com/openapi.json)
- **Design and trade-offs:** [ARCHITECTURE.md](ARCHITECTURE.md)

## Feature status

| Brief | Feature | Status | How |
|---|---|---|---|
| M1 | Auth and roles, validation, one error format | Done | JWT (customer, restaurant, rider, admin); role and ownership checks; every error is `{"error":{"code","message"}}` |
| M2 | Order state machine, idempotent creation | Done | Legal moves only, from one tested rule table; `Idempotency-Key` + request hash, safe under parallel retries |
| M3 | Rider locations, offline after 60 s | Done | Redis GEO set + last-seen sorted set; one atomic Redis round trip per ping, no Postgres write |
| M4 | Dispatch: nearest rider, 30 s offers, no double assignment, capacity | Done | Postgres job queue (`FOR UPDATE SKIP LOCKED`), conditional writes in one transaction, 4 parallel workers |
| M5 | Live tracking with ETA | Done | SSE stream: every status change plus rider location and ETA updates |
| M6 | Signed payment webhook, idempotent, pay before accept | Done | HMAC-SHA256 check in constant time, 5-minute window, event id stored once |
| M7 | AI support (`POST /api/support/ask`), delay reasons for ops | Done | 7 Gemini models tried in order (3.8 Flash first), rule-based answer last. The model reads only the caller's order, through 4 tools; `status` in the reply always comes from the database. `GET /api/support/delays` gives ops a reason code per active order |
| G1 | Integration tests for dispatch races | Done | 4 workers + every rider accepting twice at once: 0 double assignments (`cargo test`) |
| G2 | Simulator: 200 orders, 100 moving riders | Partly | `scripts/load_dispatch.py` runs 100 pinging riders and 200–300 orders end to end; riders jitter in place instead of driving routes |
| Bonus | Batching, surge, rate limiting | Not done | Cut to protect the core features |

**Load test** (`scripts/load_dispatch.py`, 100 riders, 300 orders in 2 minutes, local debug build):
300 / 300 assigned, **0 double assignments**, READY → assigned **p50 0.39 s, p95 0.65 s, p99 0.72 s**.

## Run locally

Needs: Rust (stable), Docker with Compose, `sqlx-cli`, and for the scripts `curl`, `jq`, `openssl`, `python3`.

```bash
cargo install sqlx-cli --no-default-features --features rustls,postgres
cp .env.example .env              # set real passwords and secrets
docker compose up -d --wait       # Postgres 16 + Redis 7
sqlx migrate run                  # creates the tables
cargo run
curl localhost:8080/health        # {"postgres":"ok","redis":"ok","status":"ok"}
```

Reset the local database: `sqlx database reset -y`.

## Environment variables

See `.env.example`. Never commit `.env`.

| Variable | Required | Used for |
|---|---|---|
| `HOST`, `PORT` | no (`127.0.0.1`, `8080`) | Where the server listens (`0.0.0.0` in production) |
| `LOG_LEVEL` | no (`info`) | Log filter, e.g. `info` or `warn` |
| `POSTGRES_USER`, `POSTGRES_PASSWORD`, `POSTGRES_DB` | for Compose | The Postgres container only |
| `DATABASE_URL` | yes | App connection to Postgres |
| `REDIS_URL` | yes | App connection to Redis |
| `DB_MAX_CONNECTIONS` | no (20) | Postgres pool size |
| `JWT_SECRET` | yes | Signs tokens. Generate with `openssl rand -hex 32` |
| `WEBHOOK_SECRET` | yes | Payment webhook HMAC secret (`whsec_aiopen_r2_test` on the test deployment) |
| `EVAL_ENABLED` | no (`false`) | `true` turns on the test hooks under `/api/eval` |
| `GEMINI_API_KEY` | no | AI support model key. Empty = rule-based answers only |
| `GEMINI_MODELS`, `GEMINI_URL` | no (all 7 Gemini chat models, Gemini's OpenAI-compatible endpoint) | Models, comma-separated, tried in order: `gemini-3.8-flash`, `gemini-3.6-flash`, `gemini-3.5-flash-lite`, `gemini-3.1-flash-lite`, `gemini-3-flash-preview`, `gemini-4-argon`, `gemini-3.1-pro-preview`. At startup the app lists the models the key can use and drops the rest (see the log line `support models in order`) |

With no model keys at all, `/api/support/ask` still works and answers from the rules (`"answered_by":"rules"`).

## Deployment

One AWS EC2 instance (2 GB RAM + 2 GB swap):

- **Postgres and Redis:** Docker Compose, ports bound to `127.0.0.1`, `restart: unless-stopped`.
- **App:** built natively (`cargo build --release`) and run by systemd (`deploy/tomato-live.service`, `Restart=always`).
- **HTTPS:** Cloudflare Tunnel from `tomato.riteshbuilt.com` to `localhost:8080`.

```bash
./deploy.sh   # git pull -> start DBs -> sqlx migrate run -> build -> restart -> check /health
```

If a migration fails the script stops and the old version keeps running, so always check that the final `/health` line printed.

## Test logins

There is no signup: tokens come from the test hook (needs `EVAL_ENABLED=true`).

```bash
curl -s -X POST https://tomato.riteshbuilt.com/api/eval/actors \
  -H 'Content-Type: application/json' \
  -d '{"riders":3,"restaurants":1,"customers":2,"near":{"lat":19.07,"lng":72.87},"rider_capacity":2}'
```

The response has an `id` and `token` for each rider, restaurant and customer (riders also have `capacity`). Send a token as `Authorization: Bearer <token>`. Tokens last 7 days. Admin token: `GET /api/eval/admin-token`.

## API

Full reference with schemas: [`/docs`](https://tomato.riteshbuilt.com/docs).

| Method | Path | Who |
|---|---|---|
| GET | `/health` | anyone |
| POST | `/api/eval/actors` | test hook |
| GET | `/api/eval/admin-token` | test hook |
| POST | `/api/orders` (header `Idempotency-Key`) | customer |
| GET | `/api/orders/:id` | its customer, restaurant, assigned rider, admin |
| POST | `/api/orders/:id/status` body `{"status":"ACCEPTED"}` | depends on the move |
| GET | `/api/orders/:id/track` (SSE) | as above |
| POST | `/api/payments/webhook` (header `X-Signature`) | payment provider |
| POST | `/api/riders/:id/location` body `{"lat","lng"}` | that rider |
| GET | `/api/riders/:id/offers` | that rider, admin |
| POST | `/api/riders/:id/offers/:offerId/accept` | that rider |
| GET | `/api/riders/nearby?lat&lng&radius_km` | admin |
| GET | `/docs`, `/openapi.json` | anyone |

**Order status rules:** `PLACED → ACCEPTED` (restaurant; needs payment) `→ READY` (restaurant) `→ PICKED_UP` (assigned rider) `→ DELIVERED` (assigned rider). Cancel: customer or restaurant from PLACED/ACCEPTED, admin from READY/PICKED_UP. Anything else is `409 ILLEGAL_TRANSITION`.

**Order JSON:** `{"id","customer_id","restaurant_id","rider_id","status","payment_status","items","total"}`. The server computes `total`.

### Live tracking channel (SSE)

`GET /api/orders/:id/track` with `Authorization: Bearer <token>`, or `?token=<token>` for browsers' `EventSource`. Two event types, JSON in `data:`:

```
event: status
data: {"type":"status","order_id":"…","event":"READY","note":null,"at":"2026-12-27T10:15:02.123Z"}

event: update
data: {"type":"update","order_id":"…","status":"PICKED_UP","payment_status":"PAID","rider_id":"…",
       "rider_location":{"lat":19.08,"lng":72.87},"distance_km":1.43,"eta_seconds":258}
```

- `status`: one per timeline row, history first, so no status change is ever skipped. Values: PLACED, PAID, ACCEPTED, READY, OFFERED, NO_RIDER, ASSIGNED, PICKED_UP, DELIVERED, CANCELLED.
- `update`: the current snapshot, sent whenever it changes. `eta_seconds` is null until a rider is assigned and 0 when delivered. ETA = road distance (straight line × 1.3) at 20 km/h, via the restaurant before pickup, plus 2 minutes handover.
- The stream closes by itself after DELIVERED or CANCELLED; a `: keep-alive` comment comes after 15 quiet seconds.

```bash
curl -N -H "Authorization: Bearer $TOKEN" https://tomato.riteshbuilt.com/api/orders/<id>/track
```

### Payment webhook

`X-Signature: t=<unix seconds>,v1=<hex HMAC-SHA256(secret, "<t>.<raw body>")>`, body `{"id","type":"payment.succeeded","data":{"order_id","amount"}}`. A forged signature or a timestamp more than 5 minutes off gets `401`; an event id seen before gets `409 DUPLICATE_EVENT` and changes nothing.

### AI support

```bash
curl -X POST $BASE/api/support/ask -H "Authorization: Bearer $CUSTOMER" \
  -H 'Content-Type: application/json' -d '{"question":"Why is my order late?"}'
```

```json
{"order_id":"…","question":"Why is my order late?",
 "answer":"Your food is ready and we are finding a rider for it. No rider is free nearby right now, so it is a little late.",
 "status":"READY","payment_status":"PAID","eta_seconds":null,
 "delay":{"late":true,"reason":"NO_RIDER_AVAILABLE","detail":"Food is ready; looking for a free rider nearby.","minutes_in_stage":4.2},
 "answered_by":"gemini-3.8-flash","tools_used":["get_order_status","classify_delay"]}
```

- Customers ask about their own orders (`order_id` optional: defaults to their latest). Admins can ask about any order (`order_id` required). Riders and restaurants get 403.
- Tools (no arguments, bound to the authorized order): `get_order_status`, `get_live_tracking`, `get_order_timeline`, `classify_delay`.
- Delay reasons: `ON_TIME`, `PAYMENT_PENDING`, `RESTAURANT_NOT_ACCEPTING`, `RESTAURANT_SLOW`, `NO_RIDER_AVAILABLE`, `RIDER_SLOW_TO_PICKUP`, `DELIVERY_SLOW` (plus `DELIVERED`, `CANCELLED`).
- `GET /api/support/delays` (admin): `{"late_by_reason":{"NO_RIDER_AVAILABLE":3},"orders":[…]}` for every active order.

### Errors

```json
{ "error": { "code": "ILLEGAL_TRANSITION", "message": "cannot move order from PLACED to READY" } }
```

| Status | Codes |
|---|---|
| 400 | `VALIDATION_ERROR` (bad JSON, path, query or field) |
| 401 | `UNAUTHORIZED_ACCESS` |
| 403 | `FORBIDDEN_CONTENT` |
| 404 | `NOT_FOUND` (also for someone else's order) |
| 409 | `ILLEGAL_TRANSITION`, `PAYMENT_REQUIRED`, `CONCURRENT_UPDATE`, `IDEMPOTENCY_KEY_REUSED`, `DUPLICATE_EVENT`, `OFFER_EXPIRED`, `ORDER_UNAVAILABLE`, `RIDER_AT_CAPACITY` |
| 500 | `INTERNAL_SERVER_ERROR` (details only in the server log) |

## Tests

```bash
cargo test                      # 33 tests: state machine, idempotency, webhook, Redis, dispatch races, ETA, delay rules
./scripts/run_all.sh            # HTTP smoke tests (M1-M7) against BASE_URL, default http://localhost:8080
BASE_URL=https://tomato.riteshbuilt.com ./scripts/run_all.sh
SLOW=1 ./scripts/run_all.sh     # also waits for the 60 s offline and 30 s offer timeouts
./scripts/load_dispatch.py      # 100 riders, 300 orders, reports double assignments and p50/p95/p99
python3 scripts/mock_llm.py 9911  # fake model to test M7 retries and fallback without keys (see the file header)
```

`cargo test` needs `DATABASE_URL` (each test gets its own temporary database) and a Redis at `REDIS_TEST_URL` (default `redis://127.0.0.1:6379`; tests use databases 10–15 and wipe them).

## Security notes

- The `/api/eval` hooks let anyone create users and tokens. They exist for the graders' automated tests, are off unless `EVAL_ENABLED=true`, and will be turned off after 31 Jan.
- Tokens are stateless JWTs (no database lookup per request), so a token stays valid until it expires.
- Production auth would add: signup and login (Argon2id passwords or phone OTP), admin approval of riders and restaurants, admins created only by hand, short-lived access tokens with refresh tokens, and rate limiting on login.

## AI usage log

I used Claude (chat) throughout, as the brief asks for an AI-first solution. I made the design decisions, wrote parts of the code, and integrated, ran and deployed everything; the AI drafted much of the code and tests. Honest split:

| Part | How AI was used | What I did |
|---|---|---|
| Planning | Discussed scope, Rust vs Python, crates, milestones, architecture | Chose Rust and the stack, set priorities and cuts |
| Compose, env, deploy | Drafted `docker-compose.yml`, `.env.example`, `deploy.sh`, systemd unit | Chose native builds over Docker on a 2 GB instance; set up EC2, swap, systemd, Cloudflare Tunnel |
| `config.rs`, `AppState` | Reviewed my code and explained the approach | Wrote them and fixed the problems found |
| `AppError`, `/health`, error handlers | Fixed my first `AppError`, explained Actix error routing | Wrote `/health` and the handlers |
| Schema | Drafted the migration | Reviewed it; switched to UUIDv7 generated in Rust; moved migrations out of the app |
| JWT auth, eval hook | Drafted | Reviewed, integrated, tested every case |
| M2 orders | Explained idempotency and optimistic concurrency; completed status changes and tests; fixed bugs in my code | Set the transition rules (including customer cancel after ACCEPTED); wrote the state machine and the first version of order creation |
| M6 webhook, M3 locations, M4 dispatch, M5 tracking | Wrote the code and tests | Reviewed, integrated, deployed, tested on my deployment |
| M7 AI support | Wrote the provider chain, tool loop, delay rules, tests and a mock provider to test retries and fallback | Chose Gemini with a chain of fallback models, reviewed, set up the key, tested on my deployment |
| `/docs`, scripts | Wrote the OpenAPI spec, smoke tests and load test | Ran them locally and against production |
| README, ARCHITECTURE | Drafted | Reviewed and corrected |

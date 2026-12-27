# Architecture

One Rust binary (Actix Web) with clear modules, PostgreSQL as the source of truth, Redis for rider locations, and background tasks inside the same process for dispatch and housekeeping.

## Diagram

```mermaid
flowchart LR
    subgraph Clients
        C[Customer app]
        R[Restaurant app]
        D[Rider app]
        P[Payment provider]
    end

    subgraph API["Actix Web API (one binary)"]
        O[Orders + state machine]
        W[Payment webhook<br/>HMAC check]
        L[Location pings]
        F[Offers + accept]
        T[SSE tracking]
        DW["Dispatch workers ×4<br/>(background tasks)"]
        SW["Offline sweeper<br/>(every 5 s)"]
        S["AI support<br/>tool loop + delay rules"]
    end

    LLM["7 Gemini models<br/>in order → rules"]

    PG[(PostgreSQL<br/>orders, offers, jobs,<br/>events, payments)]
    RD[(Redis<br/>riders:geo GEO set<br/>riders:seen last ping)]

    C -->|place, track| O
    C -->|SSE| T
    R -->|accept, ready| O
    P -->|signed event| W
    D -->|ping every 5 s| L
    D -->|poll, accept| F

    O -->|order + outbox job| PG
    W -->|PAID, event id| PG
    L -->|GEOADD + ZADD| RD
    F -->|conditional writes| PG
    DW -->|claim job SKIP LOCKED| PG
    DW -->|GEOSEARCH nearest| RD
    T -->|timeline + snapshot| PG
    T -->|GEOPOS| RD
    SW -->|remove silent riders| RD
    C -->|ask| S
    S -->|order facts| PG
    S -->|chat + tool calls| LLM
```

## Modules

| File | Role |
|---|---|
| `main.rs` | Startup: config, pools, routes, background tasks (4 dispatch workers, 1 offline sweeper) |
| `config.rs` | `Config` from env, `AppState` (Postgres pool, Redis connection manager, JWT keys, webhook secret), JSON/path/query error handlers |
| `auth.rs` | Roles, JWT issue/verify, `AuthUser` extractor |
| `error.rs` | `AppError`: one JSON error format; internal details only logged |
| `state.rs` | Order state machine: `OrderStatus`, `allowed_roles(from, to)` and its rule-table tests |
| `handler.rs` | HTTP routes (thin: parse, call a helper, respond) |
| `helpers.rs` | All business logic (orders, payments, locations, dispatch, tracking) and its integration tests |
| `schemas.rs`, `geo.rs` | Request/response types |
| `support.rs` | M7: model chain, tool loop, `classify_delay`, `/api/support/ask` and `/api/support/delays`, with tests |
| `evals.rs` | Test hooks (`EVAL_ENABLED`) |

Core functions take `&PgPool` / a Redis connection, not HTTP types, so tests call them directly.

## Data model

All ids are UUIDv7 generated in Rust (time-ordered, so inserts append to the index). Statuses are `TEXT` with `CHECK` constraints mapped to Rust enums.

| Table | Purpose | Constraints that protect correctness |
|---|---|---|
| `users` | Everyone: role, name, location (restaurant pickup / customer home) | role CHECK |
| `riders` | Capacity and current load | `CHECK (active_orders >= 0 AND active_orders <= capacity)` |
| `orders` | Order, items (JSONB), total (`NUMERIC(12,2)`), drop-off, status, payment, rider | `UNIQUE (customer_id, idempotency_key)`; can't leave PLACED unless PAID; PICKED_UP/DELIVERED need a rider |
| `order_events` | Timeline: every status change plus PAID, OFFERED, ASSIGNED, NO_RIDER | Feeds tracking and history |
| `payment_events` | One row per provider event | `event_id` primary key = replay protection |
| `dispatch_jobs` | Outbox queue: one job per READY order | `order_id` primary key; `run_at` = when to look at it next |
| `offers` | Offer of one order to one rider, 30 s | Partial unique index: at most one PENDING/ACCEPTED offer per order |

Redis (not durable on purpose, refreshed by the next ping):
- `riders:geo`: GEO set of rider positions, for "who is near this point, nearest first".
- `riders:seen`: sorted set rider → last ping (unix seconds), for "who is online".

## Key flows

**Order creation (M2).** `INSERT … ON CONFLICT (customer_id, idempotency_key) DO NOTHING RETURNING …`. A returned row is a new order (plus a PLACED event). No row means the key was used before: same request hash → return that order as a replay; different hash → 409. Two identical requests at the same moment meet at the unique index, so only one inserts.

**Status change (M2).** Check legality → role → ownership → payment, then `UPDATE … WHERE id = $1 AND status = <status we read>`. Zero rows means another request changed the order first → `409 CONCURRENT_UPDATE`. Side effects run in the same transaction: READY inserts the dispatch job; DELIVERED/CANCELLED free the rider's slot; CANCELLED removes the job and expires pending offers.

**Payment (M6).** Verify `X-Signature` over the raw body bytes, in constant time, within ±5 minutes. Then, in one transaction: insert the event id (conflict → 409, nothing changes), mark the order PAID, add a PAID event.

**Location ping (M3).** One atomic Redis pipeline: `GEOADD riders:geo` + `ZADD riders:seen`. No Postgres write. Nearby search uses `GEOSEARCH … ASC COUNT n WITHDIST`, then `ZMSCORE` to drop riders silent for more than 60 s. A Lua script removes silent riders every 5 s (atomic, so a rider pinging mid-sweep is never removed).

**Dispatch (M4).**

```mermaid
sequenceDiagram
    participant W as Dispatch worker
    participant PG as Postgres
    participant RD as Redis
    participant D as Rider
    W->>PG: claim due job + lock its order (FOR UPDATE OF j, o SKIP LOCKED)
    W->>PG: expire the previous offer if its 30 s are up
    W->>RD: GEOSEARCH online riders within 5 km, nearest first
    W->>PG: nearest with a free slot, never offered this order
    W->>PG: INSERT offer (expires in 30 s); job run_at = +30 s
    D->>PG: GET offers, then accept
    Note over PG: one transaction: lock order, claim offer if live,<br/>set rider if none, take a slot if under capacity, delete job
    Note over W: if nobody accepts, the job is due again at 30 s<br/>and the order moves to the next rider
```

- **The timeout is the job's next run.** No timers: when an offer is made, the job's `run_at` is set to the offer's expiry.
- **No free rider:** exponential backoff (1, 2, 4, 8, 16, then 30 s cap) and one `NO_RIDER` timeline event.

**Live tracking (M5).** `GET /api/orders/:id/track` starts a task per connection that, every second, sends new `order_events` rows as `status` events (so even back-to-back changes all arrive) and the current snapshot (status, rider location from Redis `GEOPOS`, distance, ETA) as an `update` event when it changed. It stops after DELIVERED/CANCELLED or when the client disconnects (a send fails).

**AI support (M7).** `POST /api/support/ask`:

1. Check the caller may see the order (customer: own orders only; admin: any). The model never chooses an order id.
2. Load the facts once: the tracking snapshot (status, payment, rider, ETA) and the timeline.
3. Give the model 4 tools with no arguments, all reading those facts: `get_order_status`, `get_live_tracking`, `get_order_timeline`, `classify_delay`. Up to 5 tool rounds.
4. Try the Gemini models in order: Flash models first (fast and cheap), then `gemini-4-argon` and `gemini-3.1-pro-preview`. Each call retries twice with backoff (0.5 s, 1 s) on timeouts, 429 and 5xx; any other error moves straight to the next model. The whole chain has a 25 s budget, then the rules answer. An answer that called no tool is thrown away, because it was not based on data.
   At startup the app fetches each endpoint's model list and drops models the key can't use, so a retired model is never tried. If the list can't be fetched, the configured models are kept.
5. If no model gives a grounded answer (or no keys are set), build the answer from the same facts with fixed sentences.
6. The reply's `status`, `payment_status`, `eta_seconds` and `delay` always come from the database and the rules, not from the model text.

`classify_delay` is a pure function: it finds when the current stage started (the latest matching timeline event) and compares the time spent with a limit per stage (5 min payment, 10 min restaurant accept, 20 min cooking, 3 min finding a rider or a `NO_RIDER` event, 10 min pickup, 30 min delivery). The same function feeds the customer answer and the admin report `GET /api/support/delays`.

## Concurrency: how double assignment is prevented

1. **Accept is one transaction of conditional writes:** claim the offer (`status = 'PENDING' AND expires_at > now()`), set the order's rider (`rider_id IS NULL AND status = 'READY'`), take a slot (`active_orders < capacity`). Zero rows changed at any step → 409 and roll back. Under READ COMMITTED a second writer waits for the first one's row lock, then re-checks the `WHERE` against the new row, so only one can win.
2. **Workers never collide:** `FOR UPDATE … SKIP LOCKED` gives each worker a different job; a job whose order is locked (being accepted or cancelled) is skipped until the next round.
3. **No deadlocks:** every transaction that changes an order's dispatch state locks the order row first, and the worker never waits for a lock, so no cycle of waits can form.
4. **The database backs it up:** one live offer per order (partial unique index), `active_orders <= capacity` (CHECK).
5. **Proven by tests:** G1 runs 4 workers on 20 orders and 5 riders (10 slots) while every rider accepts every offer twice at once; the load test runs 100 riders and 300 orders. Both: 0 double assignments, no rider over capacity, slot counts match orders.

**A rider accepting after the timeout** fails the `expires_at > now()` check → `409 OFFER_EXPIRED`. Meanwhile the job woke at 30 s, expired the offer and offered the order to the next nearest free rider.

**How location writes scale:** a ping is one in-memory Redis round trip and never touches Postgres; the JWT identifies the rider, so there is no lookup either. 100 riders every 5 s is 20 writes/s; Redis handles tens of thousands. More API instances can share the same Redis.

## Trade-offs

| Decision | Alternative | Why |
|---|---|---|
| Postgres decides assignment; Redis only holds locations | Everything in Redis | Assignment needs transactions and constraints; losing locations on restart is harmless |
| Postgres job table + `SKIP LOCKED` as the queue | Redis list, Kafka | The job is created in the same transaction as READY (outbox), durable, no extra infrastructure |
| One offer at a time, nearest first | Broadcast to several riders | The brief asks for nearest then next; fair to the nearest rider (the accept transaction would be safe with broadcast too) |
| Optimistic status changes (`WHERE status = $from`) | `SELECT … FOR UPDATE` | Conflicts on one order are rare; short locks; same pattern as accept. Cost: the loser gets a generic `CONCURRENT_UPDATE` |
| SSE stream polls Postgres + Redis every second | Push via Redis pub/sub | No extra wiring in every write path, works with several instances. Cost: up to 1 s delay, 2 small queries per viewer per second |
| Webhook replay → 409 | 200 for duplicates | The brief scores "replayed webhooks rejected"; one line to change |
| `TEXT` + `CHECK` statuses | Postgres enums | Plain string mapping in Rust, easy to evolve |
| UUIDv7 ids | v4, serial | Unique and hard to guess, but time-ordered for index locality |
| Migrations run by `deploy.sh` | On app start | A failed migration stops the deploy and the old version keeps serving |
| Native binary under systemd | Docker image on EC2 | Rust release builds need ~2 GB RAM; incremental builds on the instance are fast |
| Stateless JWT | Session lookups | No DB call per request; tokens can't be revoked before expiry |
| AI tools bound to one authorized order, no arguments | Tools that take an order id | The model cannot read other people's orders or invent ids, even if a prompt tries |
| Delay reason from rules; the model only words the answer | Model decides the reason | Same reason every time, testable, and ops counts can be trusted |
| Gemini through its OpenAI-compatible endpoint | Google's native API and SDK | Standard chat-completions format and tool calls, a plain HTTP client, and any compatible provider can be added by env. Cost: Gemini 3 needs its thought signature echoed back, so the model's message is kept as raw JSON |
| One provider with a model chain | Several providers | One key and one bill; the chain covers a model being down or rate-limited, and the rules cover the whole provider being down |
| Rules answer as the last fallback | Return 503 when models fail | Support keeps working with no keys, no credits or an outage |

## Scaling and known limits

- **More API instances:** possible as is (state is in Postgres/Redis; dispatch workers share the queue via `SKIP LOCKED`). Move tracking to Redis pub/sub once viewers reach the thousands.
- **Managed services:** RDS and ElastiCache need only new `DATABASE_URL` / `REDIS_URL`.
- **A rider who ignored an offer** is never offered that same order again; with only one rider nearby, the order waits for someone new.
- **Backoff retries forever** at the 30 s cap; production would alert ops after N attempts.
- **Payment amount** is logged, not enforced, if it differs from the order total (the unit is not specified).
- **ETA** is straight-line distance × 1.3 at a fixed speed; a routing service would be the upgrade.
- **AI support** has no conversation memory (one question per call) and no rate limit per user; each question can cost up to 5 model calls.
- **Not built:** batching, surge pricing, rate limiting.

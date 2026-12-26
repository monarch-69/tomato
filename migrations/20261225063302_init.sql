-- people: one table, role decides what they can do
CREATE TABLE users (
    id          UUID PRIMARY KEY,
    role        TEXT NOT NULL CHECK (role IN ('customer','restaurant','rider','admin')),
    name        TEXT NOT NULL,
    lat         DOUBLE PRECISION,          -- restaurant pickup / customer home
    lng         DOUBLE PRECISION,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE riders (
    id             UUID PRIMARY KEY REFERENCES users(id),
    capacity       INT NOT NULL DEFAULT 2 CHECK (capacity > 0),
    active_orders  INT NOT NULL DEFAULT 0,
    CHECK (active_orders >= 0 AND active_orders <= capacity)
);

CREATE TABLE orders (
    id               UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    customer_id      UUID NOT NULL REFERENCES users(id),
    restaurant_id    UUID NOT NULL REFERENCES users(id),
    rider_id         UUID REFERENCES riders(id),
    status           TEXT NOT NULL DEFAULT 'PLACED'
                     CHECK (status IN ('PLACED','ACCEPTED','READY','PICKED_UP','DELIVERED','CANCELLED')),
    payment_status   TEXT NOT NULL DEFAULT 'PENDING' CHECK (payment_status IN ('PENDING','PAID')),
    items            JSONB NOT NULL,
    total            NUMERIC(12,2) NOT NULL CHECK (total > 0),
    dropoff_lat      DOUBLE PRECISION NOT NULL,
    dropoff_lng      DOUBLE PRECISION NOT NULL,
    idempotency_key  TEXT NOT NULL,
    request_hash     TEXT NOT NULL,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (customer_id, idempotency_key),
    -- safety nets: the DB refuses states the app should never create
    CHECK (status IN ('PLACED','CANCELLED') OR payment_status = 'PAID'),
    CHECK (status NOT IN ('PICKED_UP','DELIVERED') OR rider_id IS NOT NULL)
);
CREATE INDEX ON orders (restaurant_id);
CREATE INDEX ON orders (rider_id) WHERE status IN ('READY','PICKED_UP');

-- timeline: feeds GET /orders/:id history, SSE, and the AI "why is it late?"
CREATE TABLE order_events (
    id          BIGSERIAL PRIMARY KEY,
    order_id    UUID NOT NULL REFERENCES orders(id),
    status      TEXT NOT NULL,
    note        TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX ON order_events (order_id, created_at);

-- webhook replay protection: one row per provider event id
CREATE TABLE payment_events (
    event_id     TEXT PRIMARY KEY,
    order_id     UUID NOT NULL REFERENCES orders(id),
    type         TEXT NOT NULL,
    amount       NUMERIC(12,2) NOT NULL,
    received_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- the dispatch queue (outbox): one job per order
CREATE TABLE dispatch_jobs (
    order_id    UUID PRIMARY KEY REFERENCES orders(id),
    run_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    attempts    INT NOT NULL DEFAULT 0,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX ON dispatch_jobs (run_at);

CREATE TABLE offers (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    order_id    UUID NOT NULL REFERENCES orders(id),
    rider_id    UUID NOT NULL REFERENCES riders(id),
    status      TEXT NOT NULL DEFAULT 'PENDING'
                CHECK (status IN ('PENDING','ACCEPTED','EXPIRED','REJECTED')),
    expires_at  TIMESTAMPTZ NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- at most one live offer per order, enforced by Postgres itself
CREATE UNIQUE INDEX one_live_offer_per_order ON offers (order_id)
    WHERE status IN ('PENDING','ACCEPTED');
CREATE INDEX ON offers (rider_id) WHERE status = 'PENDING';

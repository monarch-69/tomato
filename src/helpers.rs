use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, KeyInit, Mac};
use redis::aio::ConnectionManager;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    auth::{AuthUser, Role},
    error::AppError,
    geo::LatLng,
    schemas::{Item, Order, OrderRow, PaymentEvent},
    state::{allowed_roles, OrderStatus},
};

// A signed webhook older (or newer) than this is treated as a replay
const SIGNATURE_TOLERANCE_SECS: i64 = 300;

// Rider locations live only in Redis: a GEO set for "who is near" and a
// sorted set of last-ping times (unix seconds) for "who is online".
const GEO_KEY: &str = "riders:geo";
const SEEN_KEY: &str = "riders:seen";
pub const OFFLINE_AFTER_SECS: i64 = 60;
// Redis GEO cannot store points closer to the poles than this
pub const MAX_GEO_LAT: f64 = 85.051_128_78;

pub fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

// The columns of OrderRow. A macro (not a const) so concat! can build &'static str SQL, which sqlx 0.9 requires.
macro_rules! cols {
    () => { "id, customer_id, restaurant_id, rider_id, status, payment_status, items, total, request_hash" };
}

fn conflict(code: &'static str, message: impl Into<String>) -> AppError {
    AppError::Conflict { code, message: message.into() }
}

pub fn request_hash(order: &Order) -> Result<String, AppError>
{
    let bytes = serde_json::to_vec(order).map_err(|err| {
        tracing::error!("{}", err.to_string());
        AppError::Internal("internal server error".to_string())
    })?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

pub fn get_total(items: &[Item]) -> Decimal
{
    items.iter().map(|item| item.price * Decimal::from(item.qty)).sum::<Decimal>().round_dp(2)
}

pub async fn check_restaurant_exists(pool: &PgPool, restaurant_id: Uuid) -> Result<(), AppError>
{
    let found: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM users WHERE id = $1 AND role = 'restaurant')",
    )
    .bind(restaurant_id)
    .fetch_one(pool)
    .await?;
    if found { Ok(()) } else { Err(AppError::NotFound("restaurant not found".into())) }
}

pub async fn handle_dropoff(pool: &PgPool, body: &Order, customer: Uuid) -> Result<LatLng, AppError>
{
    if let Some(cords) = body.dropoff {
        return Ok(cords);
    }
    let saved: (Option<f64>, Option<f64>) = sqlx::query_as("SELECT lat, lng FROM users WHERE id = $1")
        .bind(customer)
        .fetch_one(pool)
        .await?;
    match saved {
        (Some(lat), Some(lng)) => Ok(LatLng { lat, lng }),
        _ => Err(AppError::Validation("dropoff is required: this customer has no saved location".into())),
    }
}

// Can this user see / act on this order? Admin sees everything.
fn owns(auth: &AuthUser, row: &OrderRow) -> bool {
    match auth.role {
        Role::Admin => true,
        Role::Customer => row.customer_id == auth.id,
        Role::Restaurant => row.restaurant_id == auth.id,
        Role::Rider => row.rider_id == Some(auth.id),
    }
}

// One line of an order's timeline: a status (PLACED, ...) or a dispatch/payment step (OFFERED, ASSIGNED, PAID, NO_RIDER)
async fn add_event(conn: &mut PgConnection, order_id: Uuid, kind: &str, note: Option<String>) -> Result<(), AppError> {
    sqlx::query("INSERT INTO order_events (order_id, status, note) VALUES ($1, $2, $3)")
        .bind(order_id)
        .bind(kind)
        .bind(note)
        .execute(conn)
        .await?;
    Ok(())
}

/// Returns the order and whether it is new (false = idempotent replay).
pub async fn insert_order(
    pool: &PgPool,
    customer: Uuid,
    order: &Order,
    idem_key: &str,
    req_hash: &str,
    total: Decimal,
    cords: LatLng,
) -> Result<(OrderRow, bool), AppError>
{
    let mut tx = pool.begin().await?;

    // The unique index on (customer_id, idempotency_key) decides who wins a race
    let inserted: Option<OrderRow> = sqlx::query_as(concat!(
        "INSERT INTO orders (id, customer_id, restaurant_id, items, total,
                             dropoff_lat, dropoff_lng, idempotency_key, request_hash)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (customer_id, idempotency_key) DO NOTHING
         RETURNING ", cols!()
    ))
    .bind(Uuid::now_v7())
    .bind(customer)
    .bind(order.restaurant_id)
    .bind(sqlx::types::Json(&order.items))
    .bind(total)
    .bind(cords.lat)
    .bind(cords.lng)
    .bind(idem_key)
    .bind(req_hash)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(row) = inserted else {
        // Key seen before: same body = retry (return it), different body = 409
        let old: OrderRow = sqlx::query_as(concat!(
            "SELECT ", cols!(), " FROM orders WHERE customer_id = $1 AND idempotency_key = $2"
        ))
        .bind(customer)
        .bind(idem_key)
        .fetch_one(&mut *tx)
        .await?;
        if old.request_hash != req_hash {
            return Err(conflict("IDEMPOTENCY_KEY_REUSED", "this key was already used for a different order"));
        }
        return Ok((old, false));
    };

    add_event(&mut tx, row.id, OrderStatus::Placed.as_str(), None).await?;
    tx.commit().await?;
    Ok((row, true))
}

pub async fn fetch_order(pool: &PgPool, auth: &AuthUser, id: Uuid) -> Result<OrderRow, AppError>
{
    let row: Option<OrderRow> = sqlx::query_as(concat!("SELECT ", cols!(), " FROM orders WHERE id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    // Someone else's order looks the same as a missing one
    row.filter(|r| owns(auth, r)).ok_or_else(|| AppError::NotFound("order not found".into()))
}

pub async fn change_status(pool: &PgPool, auth: &AuthUser, id: Uuid, to: OrderStatus) -> Result<OrderRow, AppError>
{
    let mut tx = pool.begin().await?;

    let row: OrderRow = sqlx::query_as(concat!("SELECT ", cols!(), " FROM orders WHERE id = $1"))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::NotFound("order not found".into()))?;
    let from = OrderStatus::parse(&row.status)?;

    // 1. legal move? 2. right role? 3. their order? 4. extra conditions
    let roles = allowed_roles(from, to);
    if roles.is_empty() {
        return Err(conflict(
            "ILLEGAL_TRANSITION",
            format!("cannot move order from {} to {}", from.as_str(), to.as_str()),
        ));
    }
    auth.require(roles)?;
    if !owns(auth, &row) {
        return Err(AppError::Forbidden);
    }
    if to == OrderStatus::Accepted && row.payment_status != "PAID" {
        return Err(conflict("PAYMENT_REQUIRED", "order is not paid yet"));
    }

    // Only succeeds if nobody changed the status since we read it
    let updated: OrderRow = sqlx::query_as(concat!(
        "UPDATE orders SET status = $3, updated_at = now()
         WHERE id = $1 AND status = $2
         RETURNING ", cols!()
    ))
    .bind(id)
    .bind(from.as_str())
    .bind(to.as_str())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| conflict("CONCURRENT_UPDATE", "order changed at the same time, please retry"))?;

    // Side effects, in the same transaction
    match to {
        OrderStatus::Ready => {
            sqlx::query("INSERT INTO dispatch_jobs (order_id) VALUES ($1) ON CONFLICT DO NOTHING")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        OrderStatus::Delivered | OrderStatus::Cancelled => {
            if let Some(rider) = row.rider_id {
                sqlx::query("UPDATE riders SET active_orders = active_orders - 1 WHERE id = $1")
                    .bind(rider)
                    .execute(&mut *tx)
                    .await?;
            }
            if to == OrderStatus::Cancelled {
                sqlx::query("DELETE FROM dispatch_jobs WHERE order_id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("UPDATE offers SET status = 'EXPIRED' WHERE order_id = $1 AND status = 'PENDING'")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        _ => {}
    }

    add_event(&mut tx, id, to.as_str(), None).await?;
    tx.commit().await?;
    Ok(updated)
}

/// Checks `X-Signature: t=<unix secs>,v1=<hex HMAC-SHA256(secret, "<t>.<raw body>")>`.
pub fn verify_signature(secret: &str, header: &str, body: &[u8], now: i64) -> Result<(), AppError>
{
    let mut t = None;
    let mut sigs = Vec::new();
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", v)) => t = Some(v),
            Some(("v1", v)) => sigs.push(v),
            _ => {}
        }
    }
    let t = t.ok_or(AppError::Unauthorized)?;
    let sent_at: i64 = t.parse().map_err(|_| AppError::Unauthorized)?;
    if (now - sent_at).abs() > SIGNATURE_TOLERANCE_SECS {
        return Err(AppError::Unauthorized);
    }

    // Sign exactly the bytes we received, with t exactly as sent
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|e| AppError::Internal(e.to_string()))?;
    mac.update(t.as_bytes());
    mac.update(b".");
    mac.update(body);

    // verify_slice compares in constant time, so timing leaks nothing about the right signature
    let valid = sigs.iter().any(|s| hex::decode(s).is_ok_and(|sig| mac.clone().verify_slice(&sig).is_ok()));
    if valid { Ok(()) } else { Err(AppError::Unauthorized) }
}

/// Records the event once; a repeated event id is rejected and changes nothing.
pub async fn process_payment(pool: &PgPool, ev: &PaymentEvent) -> Result<(), AppError>
{
    if ev.id.is_empty() || ev.id.len() > 255 {
        return Err(AppError::Validation("event id must be 1-255 chars".into()));
    }
    let mut tx = pool.begin().await?;

    let total: Decimal = sqlx::query_scalar("SELECT total FROM orders WHERE id = $1")
        .bind(ev.data.order_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::NotFound("order not found".into()))?;
    if total != ev.data.amount {
        tracing::warn!(order = %ev.data.order_id, %total, amount = %ev.data.amount, "payment amount differs from order total");
    }

    // The primary key on event_id makes this the replay check
    let first_time = sqlx::query(
        "INSERT INTO payment_events (event_id, order_id, type, amount)
         VALUES ($1, $2, $3, $4) ON CONFLICT (event_id) DO NOTHING",
    )
    .bind(&ev.id)
    .bind(ev.data.order_id)
    .bind(&ev.kind)
    .bind(ev.data.amount)
    .execute(&mut *tx)
    .await?
    .rows_affected() == 1;
    if !first_time {
        return Err(conflict("DUPLICATE_EVENT", "this event was already processed"));
    }

    if ev.kind == "payment.succeeded" {
        let paid = sqlx::query(
            "UPDATE orders SET payment_status = 'PAID', updated_at = now()
             WHERE id = $1 AND payment_status = 'PENDING'",
        )
        .bind(ev.data.order_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if paid == 1 {
            add_event(&mut tx, ev.data.order_id, "PAID", Some(ev.id.clone())).await?;
        }
    }

    tx.commit().await?;
    Ok(())
}

/// One ping = one atomic Redis round trip (GEOADD + ZADD). No Postgres write.
pub async fn record_location(redis: &mut ConnectionManager, rider: Uuid, at: LatLng, now: i64) -> Result<(), AppError>
{
    let id = rider.to_string();
    redis::pipe()
        .atomic()
        .cmd("GEOADD").arg(GEO_KEY).arg(at.lng).arg(at.lat).arg(&id).ignore()
        .cmd("ZADD").arg(SEEN_KEY).arg(now).arg(&id).ignore()
        .query_async::<()>(redis)
        .await?;
    Ok(())
}

/// Online riders within `radius_km` of `at`, nearest first, as (rider id, km away).
pub async fn nearby_riders(
    redis: &mut ConnectionManager,
    at: LatLng,
    radius_km: f64,
    limit: usize,
    now: i64,
) -> Result<Vec<(Uuid, f64)>, AppError>
{
    let found: Vec<(String, f64)> = redis::cmd("GEOSEARCH")
        .arg(GEO_KEY)
        .arg("FROMLONLAT").arg(at.lng).arg(at.lat)
        .arg("BYRADIUS").arg(radius_km).arg("km")
        .arg("ASC").arg("COUNT").arg(limit)
        .arg("WITHDIST")
        .query_async(redis)
        .await?;
    if found.is_empty() {
        return Ok(Vec::new());
    }

    // Exact offline check here; the sweeper only tidies up, it may lag by a few seconds
    let seen: Vec<Option<i64>> = redis::cmd("ZMSCORE")
        .arg(SEEN_KEY)
        .arg(found.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>())
        .query_async(redis)
        .await?;
    Ok(found
        .into_iter()
        .zip(seen)
        .filter(|(_, last)| last.is_some_and(|t| now - t <= OFFLINE_AFTER_SECS))
        .filter_map(|((id, km), _)| Uuid::parse_str(&id).ok().map(|id| (id, km)))
        .collect())
}

/// Removes riders silent for more than OFFLINE_AFTER_SECS from both sets. Returns how many.
pub async fn sweep_offline(redis: &mut ConnectionManager, now: i64) -> Result<usize, AppError>
{
    // A Lua script runs atomically, so a rider who pings mid-sweep is never removed by mistake.
    // shortcut: unpack() handles a few thousand ids per sweep, batch it beyond that
    let script = redis::Script::new(
        "local ids = redis.call('ZRANGEBYSCORE', KEYS[2], '-inf', ARGV[1])
         if #ids > 0 then
           redis.call('ZREM', KEYS[1], unpack(ids))
           redis.call('ZREM', KEYS[2], unpack(ids))
         end
         return #ids",
    );
    let removed: usize = script
        .key(GEO_KEY)
        .key(SEEN_KEY)
        .arg(now - OFFLINE_AFTER_SECS - 1)
        .invoke_async(redis)
        .await?;
    Ok(removed)
}

/// Background task: sweep offline riders every 5 seconds, forever.
pub async fn run_offline_sweeper(mut redis: ConnectionManager)
{
    let mut tick = actix_web::rt::time::interval(Duration::from_secs(5));
    loop {
        tick.tick().await;
        match sweep_offline(&mut redis, now_secs()).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(riders = n, "marked riders offline"),
            Err(e) => tracing::warn!(error = %e, "offline sweep failed"),
        }
    }
}

// ---------- M4 dispatch ----------
//
// Deadlock rule: every transaction that changes an order's dispatch state locks the ORDER row
// first (accept, status changes). The worker never waits for a lock: it SKIP LOCKs both the job
// and the order, so it can never be part of a deadlock cycle.

const DISPATCH_RADIUS_KM: f64 = 5.0;
const OFFER_TTL_SECS: f64 = 30.0;
pub const DISPATCH_WORKERS: usize = 4;

/// Handles at most one due dispatch job. Returns false when no job is due.
pub async fn dispatch_one(pool: &PgPool, redis: &mut ConnectionManager, now: i64) -> Result<bool, AppError>
{
    let mut tx = pool.begin().await?;

    // Claim one due job and lock its order. Other workers skip it and take the next job;
    // a job whose order is being accepted or cancelled right now is skipped until the next round.
    let job: Option<(Uuid, i32, String, Option<Uuid>, Option<f64>, Option<f64>)> = sqlx::query_as(
        "SELECT j.order_id, j.attempts, o.status, o.rider_id, u.lat, u.lng
         FROM dispatch_jobs j
         JOIN orders o ON o.id = j.order_id
         JOIN users u ON u.id = o.restaurant_id
         WHERE j.run_at <= now()
         ORDER BY j.run_at
         LIMIT 1
         FOR UPDATE OF j, o SKIP LOCKED",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some((order_id, attempts, status, assigned, lat, lng)) = job else {
        return Ok(false);
    };

    // Order no longer needs a rider (assigned, cancelled, ...): the job is done
    if status != "READY" || assigned.is_some() {
        sqlx::query("DELETE FROM dispatch_jobs WHERE order_id = $1").bind(order_id).execute(&mut *tx).await?;
        tx.commit().await?;
        return Ok(true);
    }

    // The 30 s are up for the previous offer: it expires, so a late accept will fail
    sqlx::query("UPDATE offers SET status = 'EXPIRED' WHERE order_id = $1 AND status = 'PENDING' AND expires_at <= now()")
        .bind(order_id)
        .execute(&mut *tx)
        .await?;

    // An offer is still running (job woke early): come back exactly when it expires
    let waiting = sqlx::query(
        "UPDATE dispatch_jobs j SET run_at = f.expires_at
         FROM offers f
         WHERE j.order_id = $1 AND f.order_id = $1 AND f.status = 'PENDING'",
    )
    .bind(order_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if waiting == 1 {
        tx.commit().await?;
        return Ok(true);
    }

    // Online riders near the restaurant, nearest first (Redis)
    let candidates = match (lat, lng) {
        (Some(lat), Some(lng)) => nearby_riders(redis, LatLng { lat, lng }, DISPATCH_RADIUS_KM, 20, now).await?,
        _ => Vec::new(),
    };
    let ids: Vec<Uuid> = candidates.iter().map(|(id, _)| *id).collect();

    // Nearest one with a free slot (active orders + live offers < capacity) who was never offered this order
    let rider: Option<Uuid> = sqlx::query_scalar(
        "SELECT r.id
         FROM UNNEST($1::uuid[]) WITH ORDINALITY AS c(id, pos)
         JOIN riders r ON r.id = c.id
         WHERE r.active_orders + (SELECT count(*) FROM offers f
                                  WHERE f.rider_id = r.id AND f.status = 'PENDING' AND f.expires_at > now()) < r.capacity
           AND NOT EXISTS (SELECT 1 FROM offers f WHERE f.order_id = $2 AND f.rider_id = r.id)
         ORDER BY c.pos
         LIMIT 1",
    )
    .bind(&ids)
    .bind(order_id)
    .fetch_optional(&mut *tx)
    .await?;

    match rider {
        Some(rider) => {
            sqlx::query(
                "INSERT INTO offers (id, order_id, rider_id, expires_at)
                 VALUES ($1, $2, $3, now() + $4 * interval '1 second')",
            )
            .bind(Uuid::now_v7())
            .bind(order_id)
            .bind(rider)
            .bind(OFFER_TTL_SECS)
            .execute(&mut *tx)
            .await?;
            // The timeout IS the job's next run: when the offer expires the job is due again
            sqlx::query(
                "UPDATE dispatch_jobs SET run_at = now() + $2 * interval '1 second', attempts = attempts + 1
                 WHERE order_id = $1",
            )
            .bind(order_id)
            .bind(OFFER_TTL_SECS)
            .execute(&mut *tx)
            .await?;
            add_event(&mut tx, order_id, "OFFERED", Some(rider.to_string())).await?;
        }
        None => {
            // Nobody free: retry with exponential backoff, 1 s, 2 s, 4 s ... capped at 30 s
            // shortcut: retries forever at the cap; add an ops alert after N attempts if needed
            let backoff = 2f64.powi(attempts.min(5)).min(30.0);
            sqlx::query(
                "UPDATE dispatch_jobs SET run_at = now() + $2 * interval '1 second', attempts = attempts + 1
                 WHERE order_id = $1",
            )
            .bind(order_id)
            .bind(backoff)
            .execute(&mut *tx)
            .await?;
            // One NO_RIDER line per order, for the AI "why is it late?" answer
            sqlx::query(
                "INSERT INTO order_events (order_id, status, note)
                 SELECT $1, 'NO_RIDER', 'no free rider nearby'
                 WHERE NOT EXISTS (SELECT 1 FROM order_events WHERE order_id = $1 AND status = 'NO_RIDER')",
            )
            .bind(order_id)
            .execute(&mut *tx)
            .await?;
        }
    }

    tx.commit().await?;
    Ok(true)
}

/// Background task: drain every due job, then wait 250 ms. Several of these run in parallel.
pub async fn run_dispatcher(pool: PgPool, mut redis: ConnectionManager)
{
    let mut tick = actix_web::rt::time::interval(Duration::from_millis(250));
    loop {
        tick.tick().await;
        loop {
            match dispatch_one(&pool, &mut redis, now_secs()).await {
                Ok(true) => continue,
                Ok(false) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "dispatch step failed");
                    break;
                }
            }
        }
    }
}

/// Live offers for one rider (GET /api/riders/:id/offers).
pub async fn rider_offers(pool: &PgPool, auth: &AuthUser, rider: Uuid) -> Result<Vec<(Uuid, Uuid)>, AppError>
{
    auth.require(&[Role::Rider, Role::Admin])?;
    if auth.role == Role::Rider && auth.id != rider {
        return Err(AppError::Forbidden);
    }
    let offers: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT id, order_id FROM offers
         WHERE rider_id = $1 AND status = 'PENDING' AND expires_at > now()
         ORDER BY created_at",
    )
    .bind(rider)
    .fetch_all(pool)
    .await?;
    Ok(offers)
}

/// The one place an order gets a rider. Every step is a conditional write in one transaction.
pub async fn accept_offer(pool: &PgPool, auth: &AuthUser, rider: Uuid, offer: Uuid) -> Result<OrderRow, AppError>
{
    auth.require(&[Role::Rider])?;
    if auth.id != rider {
        return Err(AppError::Forbidden);
    }
    let mut tx = pool.begin().await?;

    // 1. Lock the order first (the deadlock rule); this also checks the offer is this rider's
    let order_id: Uuid = sqlx::query_scalar(
        "SELECT f.order_id FROM offers f JOIN orders o ON o.id = f.order_id
         WHERE f.id = $1 AND f.rider_id = $2
         FOR UPDATE OF o",
    )
    .bind(offer)
    .bind(rider)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound("offer not found".into()))?;

    // 2. Claim the offer: only if still PENDING and inside its 30 s
    let claimed = sqlx::query(
        "UPDATE offers SET status = 'ACCEPTED'
         WHERE id = $1 AND status = 'PENDING' AND expires_at > now()",
    )
    .bind(offer)
    .execute(&mut *tx)
    .await?
    .rows_affected() == 1;
    if !claimed {
        let status: String = sqlx::query_scalar("SELECT status FROM offers WHERE id = $1")
            .bind(offer)
            .fetch_one(&mut *tx)
            .await?;
        if status == "ACCEPTED" {
            // A retry of an accept that already worked: answer the same way
            return sqlx::query_as(concat!("SELECT ", cols!(), " FROM orders WHERE id = $1"))
                .bind(order_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(AppError::from);
        }
        return Err(conflict("OFFER_EXPIRED", "this offer expired or was withdrawn"));
    }

    // 3. Give the order a rider: only if it still has none and is still READY
    let order: OrderRow = sqlx::query_as(concat!(
        "UPDATE orders SET rider_id = $2, updated_at = now()
         WHERE id = $1 AND rider_id IS NULL AND status = 'READY'
         RETURNING ", cols!()
    ))
    .bind(order_id)
    .bind(rider)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| conflict("ORDER_UNAVAILABLE", "this order no longer needs a rider"))?;

    // 4. Take one of the rider's slots: only if under capacity
    let has_slot = sqlx::query(
        "UPDATE riders SET active_orders = active_orders + 1
         WHERE id = $1 AND active_orders < capacity",
    )
    .bind(rider)
    .execute(&mut *tx)
    .await?
    .rows_affected() == 1;
    if !has_slot {
        return Err(conflict("RIDER_AT_CAPACITY", "you already carry as many orders as you can"));
    }

    // 5. Dispatch for this order is finished
    sqlx::query("DELETE FROM dispatch_jobs WHERE order_id = $1").bind(order_id).execute(&mut *tx).await?;
    add_event(&mut tx, order_id, "ASSIGNED", Some(rider.to_string())).await?;

    tx.commit().await?;
    Ok(order)
}

// ---------- M5 live tracking ----------

const RIDER_SPEED_KMH: f64 = 20.0; // typical city two-wheeler speed
const ROAD_FACTOR: f64 = 1.3; // roads are longer than a straight line
const PICKUP_SECS: f64 = 120.0; // handover time at the restaurant

/// Straight-line distance between two points on Earth, in km.
pub fn haversine_km(a: LatLng, b: LatLng) -> f64 {
    let (lat1, lat2) = (a.lat.to_radians(), b.lat.to_radians());
    let dlat = lat2 - lat1;
    let dlng = (b.lng - a.lng).to_radians();
    let h = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlng / 2.0).sin().powi(2);
    2.0 * 6371.0 * h.sqrt().asin()
}

/// (km left on the route, seconds left). None while there is no rider to measure from.
pub fn eta(status: &str, rider: Option<LatLng>, restaurant: Option<LatLng>, dropoff: LatLng) -> (Option<f64>, Option<i64>) {
    let (straight_km, extra_secs) = match (status, rider, restaurant) {
        ("DELIVERED", _, _) => return (Some(0.0), Some(0)),
        ("PICKED_UP", Some(r), _) => (haversine_km(r, dropoff), 0.0),
        ("READY", Some(r), Some(rest)) => (haversine_km(r, rest) + haversine_km(rest, dropoff), PICKUP_SECS),
        _ => return (None, None),
    };
    let km = straight_km * ROAD_FACTOR;
    let secs = km / RIDER_SPEED_KMH * 3600.0 + extra_secs;
    (Some((km * 1000.0).round() / 1000.0), Some(secs.round() as i64))
}

/// One SSE event: what the customer sees about their order right now.
#[derive(serde::Serialize, PartialEq)]
pub struct Tracking {
    pub order_id: Uuid,
    pub status: String,
    pub payment_status: String,
    pub rider_id: Option<Uuid>,
    pub rider_location: Option<LatLng>,
    pub distance_km: Option<f64>,
    pub eta_seconds: Option<i64>,
}

pub async fn tracking_snapshot(pool: &PgPool, redis: &mut ConnectionManager, order_id: Uuid) -> Result<Tracking, AppError>
{
    let (status, payment_status, rider_id, drop_lat, drop_lng, rest_lat, rest_lng): (
        String, String, Option<Uuid>, f64, f64, Option<f64>, Option<f64>,
    ) = sqlx::query_as(
        "SELECT o.status, o.payment_status, o.rider_id, o.dropoff_lat, o.dropoff_lng, u.lat, u.lng
         FROM orders o JOIN users u ON u.id = o.restaurant_id
         WHERE o.id = $1",
    )
    .bind(order_id)
    .fetch_one(pool)
    .await?;

    // The rider's last ping, straight from the Redis GEO set
    let rider_location = match rider_id {
        Some(rider) => {
            let pos: Vec<Option<(f64, f64)>> = redis::cmd("GEOPOS").arg(GEO_KEY).arg(rider.to_string()).query_async(redis).await?;
            pos.into_iter().next().flatten().map(|(lng, lat)| LatLng { lat, lng })
        }
        None => None,
    };
    let restaurant = rest_lat.zip(rest_lng).map(|(lat, lng)| LatLng { lat, lng });
    let (distance_km, eta_seconds) = eta(&status, rider_location, restaurant, LatLng { lat: drop_lat, lng: drop_lng });
    Ok(Tracking { order_id, status, payment_status, rider_id, rider_location, distance_km, eta_seconds })
}

/// Feeds one SSE connection. Two kinds of events, both with a "type" field in their JSON:
/// - "status": one per row of the order's timeline (PLACED, PAID, ACCEPTED, READY, OFFERED, ASSIGNED,
///   PICKED_UP, ...), history first. Read from order_events, so even changes made within the
///   same second are never skipped.
/// - "update": the current snapshot (status, rider location, distance, ETA), sent whenever it changes.
/// Ends after DELIVERED/CANCELLED, or as soon as the client disconnects.
// shortcut: each stream checks the database once a second (2 small queries per viewer per second);
// switch to Redis pub/sub pushes when viewers reach the thousands
pub async fn stream_tracking(
    pool: PgPool,
    mut redis: ConnectionManager,
    order_id: Uuid,
    tx: tokio::sync::mpsc::Sender<Result<actix_web::web::Bytes, std::convert::Infallible>>,
)
{
    let mut tick = actix_web::rt::time::interval(Duration::from_secs(1));
    let mut last_event: i64 = 0;
    let mut last: Option<Tracking> = None;
    let mut quiet_secs = 0;
    loop {
        tick.tick().await;
        let (mut frames, finished) = match tracking_frames(&pool, &mut redis, order_id, &mut last_event, &mut last).await {
            Ok(result) => result,
            Err(e) => {
                tracing::warn!(error = %e, order = %order_id, "tracking stream stopped");
                ("event: error\ndata: {\"type\":\"error\",\"error\":\"tracking unavailable\"}\n\n".to_string(), true)
            }
        };
        if frames.is_empty() {
            quiet_secs += 1;
            if quiet_secs < 15 {
                continue;
            }
            // A comment line keeps proxies (Cloudflare) from closing an idle stream
            frames.push_str(": keep-alive\n\n");
        }
        quiet_secs = 0;
        // A failed send means the client has gone away
        if tx.send(Ok(frames.into())).await.is_err() || finished {
            break;
        }
    }
}

// The SSE text for everything new since the last call, and whether the order is finished.
async fn tracking_frames(
    pool: &PgPool,
    redis: &mut ConnectionManager,
    order_id: Uuid,
    last_event: &mut i64,
    last: &mut Option<Tracking>,
) -> Result<(String, bool), AppError>
{
    let mut out = String::new();
    let events: Vec<(i64, String, Option<String>, String)> = sqlx::query_as(
        "SELECT id, status, note, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')
         FROM order_events WHERE order_id = $1 AND id > $2 ORDER BY id",
    )
    .bind(order_id)
    .bind(*last_event)
    .fetch_all(pool)
    .await?;
    for (id, kind, note, at) in events {
        let data = serde_json::json!({ "type": "status", "order_id": order_id, "event": kind, "note": note, "at": at });
        out.push_str(&format!("event: status\ndata: {data}\n\n"));
        *last_event = id;
    }

    let now = tracking_snapshot(pool, redis, order_id).await?;
    let finished = now.status == "DELIVERED" || now.status == "CANCELLED";
    if last.as_ref() != Some(&now) {
        let mut data = serde_json::to_value(&now).map_err(|e| AppError::Internal(e.to_string()))?;
        data["type"] = "update".into();
        out.push_str(&format!("event: update\ndata: {data}\n\n"));
        *last = Some(now);
    }
    Ok((out, finished))
}

// Each test gets a fresh database with the migrations applied
#[cfg(test)]
mod tests {
    use super::*;
    use crate::schemas::PaymentData;

    const SECRET: &str = "whsec_aiopen_r2_test";

    fn sign(secret: &str, t: i64, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("{t}.").as_bytes());
        mac.update(body);
        format!("t={t},v1={}", hex::encode(mac.finalize().into_bytes()))
    }

    fn paid_event(id: &str, order_id: Uuid, kind: &str) -> PaymentEvent {
        PaymentEvent {
            id: id.into(),
            kind: kind.into(),
            data: PaymentData { order_id, amount: Decimal::new(24000, 2) },
        }
    }

    #[test]
    fn valid_signature_passes() {
        let body = br#"{"id":"evt_1"}"#;
        assert!(verify_signature(SECRET, &sign(SECRET, 1000, body), body, 1000).is_ok());
    }

    #[test]
    fn forged_or_tampered_signatures_fail() {
        let body = br#"{"id":"evt_1"}"#;
        let wrong_secret = sign("whsec_other", 1000, body);
        let tampered_body = sign(SECRET, 1000, br#"{"id":"evt_2"}"#);
        for header in [wrong_secret.as_str(), tampered_body.as_str(), "t=1000", "v1=abcd", "garbage", "t=1000,v1=zz"] {
            assert!(matches!(verify_signature(SECRET, header, body, 1000), Err(AppError::Unauthorized)), "{header}");
        }
    }

    #[test]
    fn old_or_future_timestamps_fail() {
        let body = br#"{"id":"evt_1"}"#;
        let header = sign(SECRET, 1000, body);
        assert!(verify_signature(SECRET, &header, body, 1000 + 301).is_err());
        assert!(verify_signature(SECRET, &header, body, 1000 - 301).is_err());
        assert!(verify_signature(SECRET, &header, body, 1000 + 300).is_ok());
    }

    #[sqlx::test]
    async fn payment_marks_order_paid_once(pool: PgPool) {
        let (c, r) = (user(&pool, "customer").await, user(&pool, "restaurant").await);
        let (row, _) = place(&pool, c, &sample(r, 2), "k").await.unwrap();
        let ev = paid_event("evt_1", row.id, "payment.succeeded");

        process_payment(&pool, &ev).await.unwrap();
        let replay = process_payment(&pool, &ev).await;

        assert!(matches!(replay, Err(AppError::Conflict { code: "DUPLICATE_EVENT", .. })));
        assert_eq!(count(&pool, "SELECT count(*) FROM orders WHERE payment_status = 'PAID'").await, 1);
        assert_eq!(count(&pool, "SELECT count(*) FROM order_events WHERE status = 'PAID'").await, 1);
        // and the restaurant can now accept it
        let accepted = change_status(&pool, &as_user(r, Role::Restaurant), row.id, OrderStatus::Accepted).await.unwrap();
        assert_eq!(accepted.status, "ACCEPTED");
    }

    // Needs a running Redis (see test_redis)
    #[tokio::test]
    async fn locations_nearby_and_offline() {
        let mut redis = test_redis(15).await;

        let (near, far, stale) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let now = 1_000_000;
        record_location(&mut redis, near, LatLng { lat: 19.0700, lng: 72.8700 }, now).await.unwrap();
        record_location(&mut redis, far, LatLng { lat: 19.1200, lng: 72.8700 }, now).await.unwrap(); // ~5.5 km north
        record_location(&mut redis, stale, LatLng { lat: 19.0710, lng: 72.8700 }, now - 61).await.unwrap();

        let found = nearby_riders(&mut redis, HOME, 3.0, 10, now).await.unwrap();
        let ids: Vec<Uuid> = found.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![near], "only the near, online rider");
        assert!(found[0].1 < 0.01, "distance is in km");

        // A ping brings the stale rider back online, and moves the near rider (latest ping wins)
        record_location(&mut redis, stale, LatLng { lat: 19.0710, lng: 72.8700 }, now).await.unwrap();
        record_location(&mut redis, near, LatLng { lat: 19.0750, lng: 72.8700 }, now).await.unwrap();
        let ids: Vec<Uuid> = nearby_riders(&mut redis, HOME, 3.0, 10, now).await.unwrap().into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![stale, near], "nearest first");

        // 61 s later nobody has pinged: the search hides them, the sweep removes them
        assert!(nearby_riders(&mut redis, HOME, 10.0, 10, now + 61).await.unwrap().is_empty());
        assert_eq!(sweep_offline(&mut redis, now + 61).await.unwrap(), 3);
        assert_eq!(redis::cmd("ZCARD").arg(GEO_KEY).query_async::<i64>(&mut redis).await.unwrap(), 0);
    }

    // ---------- M4 dispatch ----------

    // Each Redis test uses its own database number on REDIS_TEST_URL (default local 6379), wiped first
    async fn test_redis(db: u8) -> ConnectionManager {
        let base = std::env::var("REDIS_TEST_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".into());
        let mut redis = ConnectionManager::new(redis::Client::open(format!("{base}/{db}")).unwrap()).await.unwrap();
        redis::cmd("FLUSHDB").query_async::<()>(&mut redis).await.unwrap();
        redis
    }

    async fn rider_at(pool: &PgPool, redis: &mut ConnectionManager, capacity: i32, at: LatLng) -> Uuid {
        let id = user(pool, "rider").await;
        sqlx::query("INSERT INTO riders (id, capacity) VALUES ($1, $2)").bind(id).bind(capacity).execute(pool).await.unwrap();
        record_location(redis, id, at, now_secs()).await.unwrap();
        id
    }

    // A paid order taken to READY, so it has a dispatch job; its restaurant is at HOME
    async fn ready_order(pool: &PgPool) -> Uuid {
        let (row, _, r) = paid_order(pool).await;
        let rest = as_user(r, Role::Restaurant);
        change_status(pool, &rest, row.id, OrderStatus::Accepted).await.unwrap();
        change_status(pool, &rest, row.id, OrderStatus::Ready).await.unwrap();
        row.id
    }

    #[sqlx::test]
    async fn dispatch_offers_nearest_rider_and_accept_assigns_once(pool: PgPool) {
        let mut redis = test_redis(14).await;
        let near = rider_at(&pool, &mut redis, 2, LatLng { lat: 19.0705, lng: 72.87 }).await;
        let far = rider_at(&pool, &mut redis, 2, LatLng { lat: 19.0900, lng: 72.87 }).await;
        let order = ready_order(&pool).await;

        assert!(dispatch_one(&pool, &mut redis, now_secs()).await.unwrap());
        let offers = rider_offers(&pool, &as_user(near, Role::Rider), near).await.unwrap();
        assert_eq!(offers.len(), 1, "nearest rider gets the offer");
        assert_eq!(offers[0].1, order);
        assert!(rider_offers(&pool, &as_user(far, Role::Rider), far).await.unwrap().is_empty());
        assert!(!dispatch_one(&pool, &mut redis, now_secs()).await.unwrap(), "job sleeps until the offer expires");

        let (offer, me) = (offers[0].0, as_user(near, Role::Rider));
        assert_eq!(accept_offer(&pool, &me, near, offer).await.unwrap().rider_id, Some(near));
        assert_eq!(accept_offer(&pool, &me, near, offer).await.unwrap().id, order, "a retried accept answers the same");
        let stranger = accept_offer(&pool, &as_user(far, Role::Rider), far, offer).await;
        assert!(matches!(stranger, Err(AppError::NotFound(_))), "another rider cannot take this offer");

        assert_eq!(count(&pool, "SELECT sum(active_orders)::bigint FROM riders").await, 1);
        assert_eq!(count(&pool, "SELECT count(*) FROM dispatch_jobs").await, 0);
    }

    #[sqlx::test]
    async fn late_accept_fails_and_order_moves_to_next_rider(pool: PgPool) {
        let mut redis = test_redis(13).await;
        let first = rider_at(&pool, &mut redis, 2, LatLng { lat: 19.0705, lng: 72.87 }).await;
        let second = rider_at(&pool, &mut redis, 2, LatLng { lat: 19.0750, lng: 72.87 }).await;
        let order = ready_order(&pool).await;
        dispatch_one(&pool, &mut redis, now_secs()).await.unwrap();
        let offer = rider_offers(&pool, &as_user(first, Role::Rider), first).await.unwrap()[0].0;

        // Pretend the 30 s passed
        sqlx::query("UPDATE offers SET expires_at = now() - interval '1 second'").execute(&pool).await.unwrap();
        sqlx::query("UPDATE dispatch_jobs SET run_at = now() - interval '1 second'").execute(&pool).await.unwrap();

        let late = accept_offer(&pool, &as_user(first, Role::Rider), first, offer).await;
        assert!(matches!(late, Err(AppError::Conflict { code: "OFFER_EXPIRED", .. })));
        assert!(dispatch_one(&pool, &mut redis, now_secs()).await.unwrap());
        let next = rider_offers(&pool, &as_user(second, Role::Rider), second).await.unwrap();
        assert_eq!(next.len(), 1, "the next nearest rider gets it");
        assert_eq!(next[0].1, order);
        assert_eq!(count(&pool, "SELECT count(*) FROM offers WHERE status = 'EXPIRED'").await, 1);
        let won = accept_offer(&pool, &as_user(second, Role::Rider), second, next[0].0).await.unwrap();
        assert_eq!(won.rider_id, Some(second));
    }

    #[sqlx::test]
    async fn no_free_rider_backs_off_and_records_why(pool: PgPool) {
        let mut redis = test_redis(11).await;
        ready_order(&pool).await;
        assert!(dispatch_one(&pool, &mut redis, now_secs()).await.unwrap());
        assert!(!dispatch_one(&pool, &mut redis, now_secs()).await.unwrap(), "retry waits for its backoff");
        assert_eq!(count(&pool, "SELECT attempts::bigint FROM dispatch_jobs").await, 1);
        assert_eq!(count(&pool, "SELECT count(*) FROM order_events WHERE status = 'NO_RIDER'").await, 1);
    }

    // G1: 4 workers dispatch 20 orders to 5 riders (capacity 2 = 10 slots) while every rider
    // accepts every offer twice, all at once. Nothing may be assigned twice or overfilled.
    #[sqlx::test]
    async fn parallel_dispatch_never_double_assigns_or_overfills(pool: PgPool) {
        let mut redis = test_redis(12).await;
        let mut riders = Vec::new();
        for i in 0..5 {
            riders.push(rider_at(&pool, &mut redis, 2, LatLng { lat: 19.07 + i as f64 * 0.001, lng: 72.87 }).await);
        }
        for _ in 0..20 {
            ready_order(&pool).await;
        }

        for _round in 0..15 {
            let mut workers = tokio::task::JoinSet::new();
            for _ in 0..4 {
                let (pool, mut redis) = (pool.clone(), redis.clone());
                workers.spawn(async move { while dispatch_one(&pool, &mut redis, now_secs()).await.unwrap() {} });
            }
            while let Some(done) = workers.join_next().await {
                done.unwrap();
            }

            let mut accepts = tokio::task::JoinSet::new();
            for &rider in &riders {
                for (offer, _) in rider_offers(&pool, &as_user(rider, Role::Rider), rider).await.unwrap() {
                    for _ in 0..2 {
                        let pool = pool.clone();
                        accepts.spawn(async move { accept_offer(&pool, &as_user(rider, Role::Rider), rider, offer).await.is_ok() });
                    }
                }
            }
            while let Some(done) = accepts.join_next().await {
                done.unwrap();
            }

            // Skip the waiting: expire leftover offers and make every job due now
            sqlx::query("UPDATE offers SET expires_at = now() WHERE status = 'PENDING'").execute(&pool).await.unwrap();
            sqlx::query("UPDATE dispatch_jobs SET run_at = now()").execute(&pool).await.unwrap();
        }

        let double_accepted = "SELECT count(*) FROM (SELECT order_id FROM offers WHERE status = 'ACCEPTED'
                               GROUP BY order_id HAVING count(*) > 1) x";
        assert_eq!(count(&pool, double_accepted).await, 0, "no order accepted twice");
        assert_eq!(count(&pool, "SELECT count(*) FROM riders WHERE active_orders > capacity").await, 0);
        let slots_mismatch = "SELECT count(*) FROM riders r
                              WHERE active_orders <> (SELECT count(*) FROM orders o WHERE o.rider_id = r.id)";
        assert_eq!(count(&pool, slots_mismatch).await, 0, "every rider's slot count matches their orders");
        assert_eq!(
            count(&pool, "SELECT count(*) FROM offers WHERE status = 'ACCEPTED'").await,
            count(&pool, "SELECT count(*) FROM orders WHERE rider_id IS NOT NULL").await,
        );
        assert_eq!(count(&pool, "SELECT count(*) FROM orders WHERE rider_id IS NOT NULL").await, 10, "all 10 slots filled");
    }

    // ---------- M5 tracking ----------

    #[test]
    fn haversine_matches_a_known_distance() {
        // Mumbai CST to Pune station is about 120 km in a straight line
        let km = haversine_km(LatLng { lat: 18.9400, lng: 72.8353 }, LatLng { lat: 18.5289, lng: 73.8744 });
        assert!((km - 119.5).abs() < 2.0, "{km}");
        assert_eq!(haversine_km(HOME, HOME), 0.0);
    }

    #[test]
    fn eta_follows_the_order_stage() {
        let (rest, drop) = (LatLng { lat: 19.07, lng: 72.87 }, LatLng { lat: 19.09, lng: 72.87 });
        let far = LatLng { lat: 19.05, lng: 72.87 };
        assert_eq!(eta("PLACED", None, Some(rest), drop), (None, None), "no rider yet");
        let (km_ready, secs_ready) = eta("READY", Some(far), Some(rest), drop);
        let (km_picked, secs_picked) = eta("PICKED_UP", Some(rest), Some(rest), drop);
        assert!(km_ready.unwrap() > km_picked.unwrap(), "before pickup the route goes via the restaurant");
        assert!(secs_ready.unwrap() > secs_picked.unwrap() + PICKUP_SECS as i64 - 1);
        // ~2.2 km straight x 1.3 at 20 km/h is about 8.7 minutes
        assert!((500..550).contains(&secs_picked.unwrap()), "{secs_picked:?}");
        assert_eq!(eta("DELIVERED", None, None, drop), (Some(0.0), Some(0)));
    }

    #[sqlx::test]
    async fn snapshot_shows_rider_and_eta_once_assigned(pool: PgPool) {
        let mut redis = test_redis(10).await;
        let rider = rider_at(&pool, &mut redis, 2, LatLng { lat: 19.0750, lng: 72.87 }).await;
        let order = ready_order(&pool).await;
        let before = tracking_snapshot(&pool, &mut redis, order).await.unwrap();
        assert_eq!((before.status.as_str(), before.rider_id, before.eta_seconds), ("READY", None, None));

        dispatch_one(&pool, &mut redis, now_secs()).await.unwrap();
        let offer = rider_offers(&pool, &as_user(rider, Role::Rider), rider).await.unwrap()[0].0;
        accept_offer(&pool, &as_user(rider, Role::Rider), rider, offer).await.unwrap();
        let after = tracking_snapshot(&pool, &mut redis, order).await.unwrap();
        assert_eq!(after.rider_id, Some(rider));
        assert!(after.rider_location.is_some() && after.eta_seconds.unwrap() > 0);
    }

    #[sqlx::test]
    async fn failed_payment_or_unknown_order_changes_nothing(pool: PgPool) {
        let (c, r) = (user(&pool, "customer").await, user(&pool, "restaurant").await);
        let (row, _) = place(&pool, c, &sample(r, 2), "k").await.unwrap();

        process_payment(&pool, &paid_event("evt_f", row.id, "payment.failed")).await.unwrap();
        assert_eq!(count(&pool, "SELECT count(*) FROM orders WHERE payment_status = 'PAID'").await, 0);

        let unknown = process_payment(&pool, &paid_event("evt_x", Uuid::now_v7(), "payment.succeeded")).await;
        assert!(matches!(unknown, Err(AppError::NotFound(_))));
    }

    const HOME: LatLng = LatLng { lat: 19.07, lng: 72.87 };

    async fn user(pool: &PgPool, role: &str) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO users (id, role, name, lat, lng) VALUES ($1, $2, 'test', 19.07, 72.87)")
            .bind(id)
            .bind(role)
            .execute(pool)
            .await
            .unwrap();
        id
    }

    fn as_user(id: Uuid, role: Role) -> AuthUser {
        AuthUser { id, role }
    }

    fn sample(restaurant: Uuid, qty: u16) -> Order {
        Order {
            restaurant_id: restaurant,
            items: vec![Item { name: "Paneer roll".into(), price: Decimal::new(12000, 2), qty }],
            dropoff: None,
        }
    }

    async fn place(pool: &PgPool, customer: Uuid, order: &Order, key: &str) -> Result<(OrderRow, bool), AppError> {
        insert_order(pool, customer, order, key, &request_hash(order).unwrap(), get_total(&order.items), HOME).await
    }

    async fn count(pool: &PgPool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    // A paid, PLACED order; returns (order, customer, restaurant)
    async fn paid_order(pool: &PgPool) -> (OrderRow, Uuid, Uuid) {
        let (c, r) = (user(pool, "customer").await, user(pool, "restaurant").await);
        let (row, _) = place(pool, c, &sample(r, 2), "k").await.unwrap();
        sqlx::query("UPDATE orders SET payment_status = 'PAID' WHERE id = $1")
            .bind(row.id)
            .execute(pool)
            .await
            .unwrap();
        (row, c, r)
    }

    #[sqlx::test]
    async fn retry_returns_same_order_without_duplicates(pool: PgPool) {
        let (c, r) = (user(&pool, "customer").await, user(&pool, "restaurant").await);
        let order = sample(r, 2);
        let (first, first_new) = place(&pool, c, &order, "k1").await.unwrap();
        let (second, second_new) = place(&pool, c, &order, "k1").await.unwrap();

        assert!(first_new && !second_new);
        assert_eq!(first.id, second.id);
        assert_eq!(first.total, Decimal::new(24000, 2));
        assert_eq!(count(&pool, "SELECT count(*) FROM orders").await, 1);
        assert_eq!(count(&pool, "SELECT count(*) FROM order_events").await, 1);
    }

    #[sqlx::test]
    async fn reused_key_with_different_body_is_rejected(pool: PgPool) {
        let (c, r) = (user(&pool, "customer").await, user(&pool, "restaurant").await);
        place(&pool, c, &sample(r, 2), "k1").await.unwrap();
        let res = place(&pool, c, &sample(r, 3), "k1").await;

        assert!(matches!(res, Err(AppError::Conflict { code: "IDEMPOTENCY_KEY_REUSED", .. })));
        assert_eq!(count(&pool, "SELECT count(*) FROM orders").await, 1);
    }

    #[sqlx::test]
    async fn parallel_retries_create_one_order(pool: PgPool) {
        let (c, r) = (user(&pool, "customer").await, user(&pool, "restaurant").await);
        let order = sample(r, 2);
        let (a, b) = tokio::join!(place(&pool, c, &order, "k1"), place(&pool, c, &order, "k1"));

        assert_eq!(a.unwrap().0.id, b.unwrap().0.id);
        assert_eq!(count(&pool, "SELECT count(*) FROM orders").await, 1);
    }

    #[sqlx::test]
    async fn accept_requires_payment(pool: PgPool) {
        let (c, r) = (user(&pool, "customer").await, user(&pool, "restaurant").await);
        let (row, _) = place(&pool, c, &sample(r, 2), "k").await.unwrap();
        let rest = as_user(r, Role::Restaurant);

        let res = change_status(&pool, &rest, row.id, OrderStatus::Accepted).await;
        assert!(matches!(res, Err(AppError::Conflict { code: "PAYMENT_REQUIRED", .. })));

        sqlx::query("UPDATE orders SET payment_status = 'PAID' WHERE id = $1")
            .bind(row.id)
            .execute(&pool)
            .await
            .unwrap();
        let ok = change_status(&pool, &rest, row.id, OrderStatus::Accepted).await.unwrap();
        assert_eq!(ok.status, "ACCEPTED");
    }

    #[sqlx::test]
    async fn illegal_or_foreign_moves_are_rejected(pool: PgPool) {
        let (row, c, r) = paid_order(&pool).await;
        let other_restaurant = user(&pool, "restaurant").await;

        let skip = change_status(&pool, &as_user(r, Role::Restaurant), row.id, OrderStatus::Ready).await;
        assert!(matches!(skip, Err(AppError::Conflict { code: "ILLEGAL_TRANSITION", .. })));

        let foreign = change_status(&pool, &as_user(other_restaurant, Role::Restaurant), row.id, OrderStatus::Accepted).await;
        assert!(matches!(foreign, Err(AppError::Forbidden)));

        let wrong_role = change_status(&pool, &as_user(c, Role::Customer), row.id, OrderStatus::Accepted).await;
        assert!(matches!(wrong_role, Err(AppError::Forbidden)));
    }

    #[sqlx::test]
    async fn parallel_accepts_let_exactly_one_win(pool: PgPool) {
        let (row, _, r) = paid_order(&pool).await;
        let rest = as_user(r, Role::Restaurant);
        let (a, b) = tokio::join!(
            change_status(&pool, &rest, row.id, OrderStatus::Accepted),
            change_status(&pool, &rest, row.id, OrderStatus::Accepted),
        );

        assert_eq!(a.is_ok() as u8 + b.is_ok() as u8, 1);
        assert_eq!(count(&pool, "SELECT count(*) FROM order_events WHERE status = 'ACCEPTED'").await, 1);
    }

    #[sqlx::test]
    async fn ready_queues_dispatch_and_cancel_clears_it(pool: PgPool) {
        let (row, _, r) = paid_order(&pool).await;
        let rest = as_user(r, Role::Restaurant);
        change_status(&pool, &rest, row.id, OrderStatus::Accepted).await.unwrap();
        change_status(&pool, &rest, row.id, OrderStatus::Ready).await.unwrap();
        assert_eq!(count(&pool, "SELECT count(*) FROM dispatch_jobs").await, 1);

        let admin = as_user(user(&pool, "admin").await, Role::Admin);
        let cancelled = change_status(&pool, &admin, row.id, OrderStatus::Cancelled).await.unwrap();
        assert_eq!(cancelled.status, "CANCELLED");
        assert_eq!(count(&pool, "SELECT count(*) FROM dispatch_jobs").await, 0);
    }

    #[sqlx::test]
    async fn customers_only_see_their_own_orders(pool: PgPool) {
        let (row, c, r) = paid_order(&pool).await;
        let stranger = user(&pool, "customer").await;

        assert!(fetch_order(&pool, &as_user(c, Role::Customer), row.id).await.is_ok());
        assert!(fetch_order(&pool, &as_user(r, Role::Restaurant), row.id).await.is_ok());
        let res = fetch_order(&pool, &as_user(stranger, Role::Customer), row.id).await;
        assert!(matches!(res, Err(AppError::NotFound(_))));
    }
}

use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    auth::{AuthUser, Role},
    error::AppError,
    geo::LatLng,
    schemas::{Item, Order, OrderRow},
    state::{allowed_roles, OrderStatus},
};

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

async fn add_event(conn: &mut PgConnection, order_id: Uuid, status: OrderStatus) -> Result<(), AppError> {
    sqlx::query("INSERT INTO order_events (order_id, status) VALUES ($1, $2)")
        .bind(order_id)
        .bind(status.as_str())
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

    add_event(&mut tx, row.id, OrderStatus::Placed).await?;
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

    add_event(&mut tx, id, to).await?;
    tx.commit().await?;
    Ok(updated)
}

// Each test gets a fresh database with the migrations applied
#[cfg(test)]
mod tests {
    use super::*;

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

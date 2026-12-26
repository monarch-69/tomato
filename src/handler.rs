use std::time::{SystemTime, UNIX_EPOCH};

use actix_web::{HttpRequest, HttpResponse, Responder, get, http::StatusCode, post, routes, web::{Bytes, Data, Json, Path}};
use serde_json::json;
use uuid::Uuid;
use validator::Validate;

use crate::{
    auth::{AuthUser, Role},
    config::AppState,
    error::AppError,
    helpers::{change_status, check_restaurant_exists, fetch_order, get_total, handle_dropoff, insert_order, process_payment, request_hash, verify_signature},
    schemas::{Order, PaymentEvent, StatusReq},
};

#[get("/health")]
pub async fn health_check(state: Data<AppState>) -> impl Responder
{
    let pgrs_health = sqlx::query("SELECT 1")
        .execute(&state.db_conn_pool)
        .await;
    let redis_health: Result<String, _> = redis::cmd("ping").
        query_async(&mut state.redis_conn_man.clone())
        .await;

    let message: (StatusCode, String, String) = match (pgrs_health, redis_health) {
        (Ok(_), Ok(_)) => (StatusCode::OK, "ok".to_string(), "ok".to_string()),
        (Ok(_), Err(_)) => (StatusCode::SERVICE_UNAVAILABLE, "ok".to_string(), "down".to_string()),
        (Err(_), Ok(_)) => (StatusCode::SERVICE_UNAVAILABLE, "down".to_string(), "ok".to_string()),
        (Err(_), Err(_)) => (StatusCode::SERVICE_UNAVAILABLE, "down".to_string(), "down".to_string())
    };

    HttpResponse::build(message.0).json(json!({
        "status": match message.0 {
            StatusCode::OK => "ok".to_string(),
            _ => "degrade".to_string()
        },
        "postgres": message.1,
        "redis": message.2
    }))
}

#[post("/api/orders")]
pub async fn create_order(
    req: HttpRequest,
    auth: AuthUser,
    body: Json<Order>,
    state: Data<AppState>
) -> Result<HttpResponse, AppError>
{
    auth.require(&[Role::Customer])?;
    // Json only parses; the validator rules run only when called
    body.validate().map_err(|e| AppError::Validation(e.to_string()))?;
    let key = req
        .headers()
        .get("Idempotency-Key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|k| !k.is_empty() && k.len() <= 255)
        .ok_or_else(|| AppError::Validation("Idempotency-Key header is required (1-255 chars)".into()))?;

    let pool = &state.db_conn_pool;
    check_restaurant_exists(pool, body.restaurant_id).await?;
    let hash = request_hash(&body)?; // the body as sent, before dropoff is filled in
    let dropoff = handle_dropoff(pool, &body, auth.id).await?;
    let (order, is_new) = insert_order(pool, auth.id, &body, key, &hash, get_total(&body.items), dropoff).await?;

    let mut resp = HttpResponse::Created();
    if !is_new {
        resp.insert_header(("Idempotent-Replayed", "true"));
    }
    Ok(resp.json(order))
}

#[get("/api/orders/{id}")]
pub async fn show_order(
    auth: AuthUser,
    id: Path<Uuid>,
    state: Data<AppState>
) -> Result<HttpResponse, AppError>
{
    let order = fetch_order(&state.db_conn_pool, &auth, id.into_inner()).await?;
    Ok(HttpResponse::Ok().json(order))
}

#[post("/api/orders/{id}/status")]
pub async fn update_order_status(
    auth: AuthUser,
    id: Path<Uuid>,
    body: Json<StatusReq>,
    state: Data<AppState>
) -> Result<HttpResponse, AppError>
{
    let order = change_status(&state.db_conn_pool, &auth, id.into_inner(), body.status).await?;
    Ok(HttpResponse::Ok().json(order))
}

#[post("/api/payments/webhook")]
pub async fn payment_webhook(
    req: HttpRequest,
    body: Bytes,
    state: Data<AppState>
) -> Result<HttpResponse, AppError>
{
    // Raw bytes, not Json: the signature covers the body exactly as sent
    let signature = req
        .headers()
        .get("X-Signature")
        .and_then(|v| v.to_str().ok())
        .ok_or(AppError::Unauthorized)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| AppError::Internal(e.to_string()))?.as_secs() as i64;
    verify_signature(&state.webhook_secret, signature, &body, now)?;

    let event: PaymentEvent = serde_json::from_slice(&body).map_err(|e| AppError::Validation(e.to_string()))?;
    process_payment(&state.db_conn_pool, &event).await?;
    Ok(HttpResponse::Ok().json(json!({ "received": true })))
}

#[routes]
#[get("/")]
#[get("/home")]
#[get("/index")]
pub async fn index() -> impl Responder
{
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(include_str!("../static/index.html"))
}

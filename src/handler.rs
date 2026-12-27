use actix_web::{FromRequest, HttpRequest, HttpResponse, Responder, get, http::StatusCode, post, routes, web::{Bytes, Data, Json, Path, Query}};
use serde::Deserialize;
use tokio_stream::wrappers::ReceiverStream;
use serde_json::json;
use uuid::Uuid;
use validator::Validate;

use crate::{
    auth::{AuthUser, Role},
    config::AppState,
    error::AppError,
    geo::LatLng,
    helpers::{
        accept_offer, change_status, check_restaurant_exists, fetch_order, get_total, handle_dropoff, insert_order,
        nearby_riders, now_secs, process_payment, record_location, request_hash, rider_offers, stream_tracking,
        verify_signature, MAX_GEO_LAT,
    },
    schemas::{NearbyQuery, Order, PaymentEvent, StatusReq},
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
    verify_signature(&state.webhook_secret, signature, &body, now_secs())?;

    let event: PaymentEvent = serde_json::from_slice(&body).map_err(|e| AppError::Validation(e.to_string()))?;
    process_payment(&state.db_conn_pool, &event).await?;
    Ok(HttpResponse::Ok().json(json!({ "received": true })))
}

#[post("/api/riders/{id}/location")]
pub async fn rider_location(
    auth: AuthUser,
    id: Path<Uuid>,
    body: Json<LatLng>,
    state: Data<AppState>
) -> Result<HttpResponse, AppError>
{
    auth.require(&[Role::Rider])?;
    let rider = id.into_inner();
    if auth.id != rider {
        return Err(AppError::Forbidden); // a rider may only report their own location
    }
    body.validate().map_err(|e| AppError::Validation(e.to_string()))?;
    if body.lat.abs() > MAX_GEO_LAT {
        return Err(AppError::Validation(format!("lat must be within ±{MAX_GEO_LAT}")));
    }
    record_location(&mut state.redis_conn_man.clone(), rider, *body, now_secs()).await?;
    Ok(HttpResponse::Ok().json(json!({ "rider_id": rider, "online": true })))
}

// Ops view of online riders near a point; dispatch uses the same nearby_riders()
#[get("/api/riders/nearby")]
pub async fn riders_nearby(
    auth: AuthUser,
    query: Query<NearbyQuery>,
    state: Data<AppState>
) -> Result<HttpResponse, AppError>
{
    auth.require(&[Role::Admin])?;
    query.validate().map_err(|e| AppError::Validation(e.to_string()))?;
    let at = LatLng { lat: query.lat, lng: query.lng };
    let found = nearby_riders(&mut state.redis_conn_man.clone(), at, query.radius_km.unwrap_or(3.0), 50, now_secs()).await?;
    let riders: Vec<_> = found.iter().map(|(id, km)| json!({ "rider_id": id, "distance_km": km })).collect();
    Ok(HttpResponse::Ok().json(json!({ "riders": riders })))
}

#[get("/api/riders/{id}/offers")]
pub async fn list_rider_offers(
    auth: AuthUser,
    id: Path<Uuid>,
    state: Data<AppState>
) -> Result<HttpResponse, AppError>
{
    let offers = rider_offers(&state.db_conn_pool, &auth, id.into_inner()).await?;
    let offers: Vec<_> = offers.iter().map(|(offer, order)| json!({ "offer_id": offer, "order_id": order })).collect();
    Ok(HttpResponse::Ok().json(json!({ "offers": offers })))
}

#[post("/api/riders/{id}/offers/{offer_id}/accept")]
pub async fn accept_rider_offer(
    auth: AuthUser,
    path: Path<(Uuid, Uuid)>,
    state: Data<AppState>
) -> Result<HttpResponse, AppError>
{
    let (rider, offer) = path.into_inner();
    let order = accept_offer(&state.db_conn_pool, &auth, rider, offer).await?;
    Ok(HttpResponse::Ok().json(order))
}

#[derive(Deserialize)]
pub struct TokenQuery {
    token: Option<String>,
}

#[get("/api/orders/{id}/track")]
pub async fn track_order(
    req: HttpRequest,
    id: Path<Uuid>,
    query: Query<TokenQuery>,
    state: Data<AppState>
) -> Result<HttpResponse, AppError>
{
    // Browsers' EventSource cannot send headers, so this route also takes ?token=
    let auth = match AuthUser::extract(&req).await {
        Ok(auth) => auth,
        Err(_) => state.jwt.verify(query.token.as_deref().ok_or(AppError::Unauthorized)?)?,
    };
    let order_id = id.into_inner();
    fetch_order(&state.db_conn_pool, &auth, order_id).await?; // 404 unless it is theirs

    let (tx, rx) = tokio::sync::mpsc::channel(16);
    actix_web::rt::spawn(stream_tracking(state.db_conn_pool.clone(), state.redis_conn_man.clone(), order_id, tx));
    Ok(HttpResponse::Ok()
        .content_type("text/event-stream")
        .insert_header(("Cache-Control", "no-cache"))
        .insert_header(("X-Accel-Buffering", "no"))
        .streaming(ReceiverStream::new(rx)))
}

// OpenAPI docs: Swagger UI at /docs, the spec itself at /openapi.json
#[get("/docs")]
pub async fn api_docs() -> impl Responder
{
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(include_str!("../static/docs.html"))
}

#[get("/openapi.json")]
pub async fn openapi_spec() -> impl Responder
{
    HttpResponse::Ok()
        .content_type("application/json")
        .body(include_str!("../static/openapi.json"))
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

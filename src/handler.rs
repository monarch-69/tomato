use actix_web::{HttpRequest, HttpResponse, Responder, get, http::StatusCode, web::Data, routes, Result};
use serde_json::json;

use crate::state::AppState;

#[get("/health")]
pub async fn health_check(
    _req: HttpRequest,
    state: Data<AppState>
) ->impl Responder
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

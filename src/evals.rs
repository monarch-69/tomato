// eval.rs
use actix_web::{web, HttpResponse};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;
use validator::Validate;
use sqlx::PgConnection;

use crate::{auth::Role, error::AppError, config::AppState, geo::LatLng};

#[derive(Deserialize, Validate)]
pub struct ActorsReq {
    #[serde(default)] #[validate(range(max = 1000))]
    riders: u32,
    #[serde(default)] #[validate(range(max = 1000))]
    restaurants: u32,
    #[serde(default)] #[validate(range(max = 1000))]
    customers: u32,
    #[validate(nested)]
    near: LatLng,
    #[serde(default = "default_capacity")] #[validate(range(min = 1, max = 10))]
    rider_capacity: i32,
}

fn default_capacity() -> i32 { 2 }

#[derive(Serialize)]
struct RiderOut { id: Uuid, token: String, capacity: i32 }

#[derive(Serialize)]
struct ActorOut { id: Uuid, token: String }

#[derive(Serialize)]
struct ActorsResp { riders: Vec<RiderOut>, restaurants: Vec<ActorOut>, customers: Vec<ActorOut> }

// random point within about 2 km of `p`
fn jitter(p: LatLng) -> (f64, f64) {
    let dlat = (rand::random::<f64>() - 0.5) * 0.036;
    let dlng = (rand::random::<f64>() - 0.5) * 0.036 / p.lat.to_radians().cos();
    (p.lat + dlat, p.lng + dlng)
}

async fn insert_users(
    conn: &mut PgConnection, role: Role, n: u32, near: LatLng,
) -> Result<Vec<Uuid>, AppError> {
    let ids: Vec<Uuid> = (0..n).map(|_| Uuid::now_v7()).collect();
    let names: Vec<String> = (1..=n).map(|i| format!("{}-{i}", role.as_str())).collect();
    let (lats, lngs): (Vec<f64>, Vec<f64>) = (0..n).map(|_| jitter(near)).unzip();
    sqlx::query(
        "INSERT INTO users (id, role, name, lat, lng)
         SELECT u.id, $2, u.name, u.lat, u.lng
         FROM UNNEST($1::uuid[], $3::text[], $4::float8[], $5::float8[]) AS u(id, name, lat, lng)",
    )
    .bind(&ids).bind(role.as_str()).bind(&names).bind(&lats).bind(&lngs)
    .execute(&mut *conn)
    .await?;
    Ok(ids)
}

async fn create_actors(
    state: web::Data<AppState>, body: web::Json<ActorsReq>,
) -> Result<HttpResponse, AppError> {
    body.validate().map_err(|e| AppError::Validation(e.to_string()))?;

    let mut tx = state.db_conn_pool.begin().await?;
    let rider_ids = insert_users(&mut tx, Role::Rider, body.riders, body.near).await?;
    sqlx::query("INSERT INTO riders (id, capacity) SELECT id, $2 FROM UNNEST($1::uuid[]) AS t(id)")
        .bind(&rider_ids).bind(body.rider_capacity)
        .execute(&mut *tx).await?;
    let restaurant_ids = insert_users(&mut tx, Role::Restaurant, body.restaurants, body.near).await?;
    let customer_ids = insert_users(&mut tx, Role::Customer, body.customers, body.near).await?;
    tx.commit().await?;

    let jwt = &state.jwt;
    let riders = rider_ids.into_iter()
        .map(|id| Ok(RiderOut { id, token: jwt.issue(id, Role::Rider)?, capacity: body.rider_capacity }))
        .collect::<Result<Vec<_>, AppError>>()?;
    let actors = |ids: Vec<Uuid>, role| ids.into_iter()
        .map(|id| Ok(ActorOut { id, token: jwt.issue(id, role)? }))
        .collect::<Result<Vec<_>, AppError>>();

    Ok(HttpResponse::Ok().json(ActorsResp {
        riders,
        restaurants: actors(restaurant_ids, Role::Restaurant)?,
        customers: actors(customer_ids, Role::Customer)?,
    }))
}

async fn admin_token(state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO users (id, role, name) VALUES ($1, 'admin', 'admin')")
        .bind(id).execute(&state.db_conn_pool).await?;
    Ok(HttpResponse::Ok().json(json!({ "id": id, "token": state.jwt.issue(id, Role::Admin)? })))
}

pub fn routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/api/eval/actors", web::post().to(create_actors))
       .route("/api/eval/admin-token", web::get().to(admin_token));
}

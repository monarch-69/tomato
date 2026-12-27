mod config;
mod error;
mod handler;
mod auth;
mod evals;
mod state;
mod schemas;
mod geo;
mod helpers;
mod support;

use actix_web::{App, HttpServer, web};
use dotenvy::dotenv;
use actix_web::web::Data;
use crate::config::{Config as MyAppConfig, json_config, path_config, query_config};
use crate::handler::{accept_rider_offer, api_docs, create_order, health_check, index, list_rider_offers, openapi_spec, payment_webhook, rider_location, riders_nearby, show_order, track_order, update_order_status};
use crate::config::AppState;

// Util functions for main
// enable tracing
fn enable_tracing(log_level: &str) -> Result<(), Box<dyn std::error::Error>>
{
    tracing_subscriber::fmt()
        .with_env_filter(log_level)
        .try_init()
        .map_err(|err| err.to_string())?;

    Ok(())
}

fn read_config() -> Result<MyAppConfig, Box<dyn std::error::Error>>
{
    Ok(MyAppConfig::from_env()?)
}

// this function will generate the pg pool and redis connection manager
// postgres pool and redis connection manager are app state, as they are created inside the app
async fn get_app_state(config: &MyAppConfig) -> Result<AppState, Box<dyn std::error::Error>>
{
    Ok(AppState::create(config).await?)
}


#[actix_web::main]
async fn main() -> Result<(), Box<dyn std::error::Error>>
{
    // Read the config
    dotenv().ok();
    
    let config: MyAppConfig = read_config()?;
    // Enabling the logging
    enable_tracing(&config.log_level)?;
    let app_state_init: AppState = get_app_state(&config).await?;
    // Spinning up the web server with the app data
    let state = Data::new(app_state_init);
    // One background sweeper per process marks silent riders offline
    actix_web::rt::spawn(helpers::run_offline_sweeper(state.redis_conn_man.clone()));
    // Dispatch workers share one job queue; SKIP LOCKED keeps them off each other's jobs
    for _ in 0..helpers::DISPATCH_WORKERS {
        actix_web::rt::spawn(helpers::run_dispatcher(state.db_conn_pool.clone(), state.redis_conn_man.clone()));
    }
    
    HttpServer::new(move || 
        App::new()
        .app_data(json_config())
        .app_data(path_config())
        .app_data(query_config())
        .app_data(state.clone())
        .service(index)
        .service(health_check)
        .service(create_order)
        .service(show_order)
        .service(update_order_status)
        .service(payment_webhook)
        .service(rider_location)
        .service(riders_nearby)
        .service(list_rider_offers)
        .service(accept_rider_offer)
        .service(track_order)
        .service(api_docs)
        .service(openapi_spec)
        .configure(support::routes)
        .configure(|c| if config.eval_enabled { evals::routes(c); })
        .default_service(web::to(crate::error::url_not_found))
    )
    .bind((config.host.as_str(), config.port))?
    .run()
    .await?;

    Ok(())
}

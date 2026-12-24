mod config;
mod state;
mod error;
mod handler;

use actix_web::{App, HttpResponse, HttpServer, web};
use dotenvy::dotenv;
use actix_web::web::Data;
use crate::config::{Config as MyAppConfig, json_config, path_config, query_config};
use crate::handler::health_check;
use crate::state::AppState;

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
    HttpServer::new(move || 
        App::new()
        .app_data(json_config)
        .app_data(path_config)
        .app_data(query_config)
        .app_data(state.clone())
        .route("/hello", web::get().to(HttpResponse::Ok))
        .service(health_check)
        .default_service(web::to(crate::error::url_not_found))
    )
    .bind((config.host.as_str(), config.port))?
    .run()
    .await?;

    Ok(())
}

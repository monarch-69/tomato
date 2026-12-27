#[allow(unused)]

use actix_web::web::{JsonConfig, PathConfig, QueryConfig};
use sqlx::postgres::{PgPool, PgPoolOptions};
use std::time::Duration;
use redis::{Client, aio::ConnectionManager};

use crate::auth::JwtKeys;
use crate::error::AppError;

#[derive(Clone)]
pub struct AppState {
    pub db_conn_pool: PgPool,
    pub redis_conn_man: ConnectionManager,
    pub jwt: JwtKeys,
    pub webhook_secret: String,
    pub llm: Vec<crate::support::LlmProvider>,
    pub http: reqwest::Client
}

impl AppState
{
    pub async fn create(config: &Config) -> Result<Self, Box<dyn std::error::Error>>
    {
        // First initialize postgres pool
        let db_conn_pool: PgPool = PgPoolOptions::new()
            .max_connections(config.db_max_conn)
            .acquire_timeout(Duration::from_secs(3))
            .connect(&config.db_url)
            .await?;

        // Now initalizing redis client and then connection manager
        let redis_client: Client = Client::open(config.redis_url.as_str())?;
        let redis_conn_man: ConnectionManager = ConnectionManager::new(redis_client).await?;
        let jwt : JwtKeys = JwtKeys::new(&config.jwt_secret)?;

        // AI support models: Gemini models in order; no key = rules only
        let http = crate::support::http_client();
        let llm = crate::support::only_available(&http, crate::support::providers_from_env()).await;
        Ok(AppState {
            db_conn_pool, redis_conn_man, jwt,
            webhook_secret: config.webhook_secret.clone(),
            llm, http,
        })
    }
}

pub struct Config {
    // for the server / app config
    pub host: String,
    pub log_level: String,
    pub db_url: String,
    pub redis_url: String,
    pub jwt_secret: String,
    pub webhook_secret: String,
    pub db_max_conn: u32,
    pub port: u16,
    pub eval_enabled: bool
}

impl Config
{
    pub fn from_env() -> Result<Self, String>
    {
        use std::env::var;

        let host: String = var("HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
        let port_str: String = var("PORT").unwrap_or_else(|_| "8080".to_string());
        let port: u16 = port_str.parse::<u16>().map_err(|_| "error reading port number, check the value")?;
        let log_level: String = var("LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
        let db_url: String = var("DATABASE_URL").map_err(|_| "DATABASE_URL is missing".to_string())?;
        let redis_url: String = var("REDIS_URL").map_err(|_| "REDIS_URL is missing".to_string())?;
        let db_max_conn_str: String = var("DB_MAX_CONNECTIONS").unwrap_or_else(|_| 20.to_string());
        let db_max_conn: u32 = db_max_conn_str.parse::<u32>()
                                .map_err(|_| "error reading DB_MAX_CONNECTIONS, check the value")?;
        let jwt_secret: String = var("JWT_SECRET").map_err(|err| err.to_string())?;
        let webhook_secret: String = var("WEBHOOK_SECRET").map_err(|_| "WEBHOOK_SECRET is missing".to_string())?;
        let eval_enabled_str: String = var("EVAL_ENABLED").unwrap_or_else(|_| "false".to_string());
        let eval_enabled: bool = eval_enabled_str == "true";

        Ok(Config { host, log_level, db_url, redis_url, db_max_conn, port, jwt_secret, webhook_secret, eval_enabled })
    }
}

// Json, PathConfig and QueryConfig settings
pub fn json_config() -> JsonConfig
{
    JsonConfig::default()
        .limit(16 * 1024) // 16 KB
        .error_handler(|err, _| AppError::Validation(err.to_string()).into())
}

pub fn path_config() -> PathConfig
{
    PathConfig::default()
        .error_handler(|err, _| AppError::Validation(err.to_string()).into())
}

pub fn query_config() -> QueryConfig
{
    QueryConfig::default()
        .error_handler(|err, _| AppError::Validation(err.to_string()).into())
}

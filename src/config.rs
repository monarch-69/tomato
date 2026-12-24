#[allow(unused)]

use actix_web::web::{JsonConfig, PathConfig, QueryConfig};

use crate::error::AppError;

pub struct Config {
    // for the server / app config
    pub host: String,
    pub log_level: String,
    pub db_url: String,
    pub redis_url: String,
    pub db_max_conn: u32,
    pub port: u16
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
        
        Ok(Config { host, log_level, db_url, redis_url, db_max_conn, port })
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

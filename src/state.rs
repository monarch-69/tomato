#![allow(unused)]

use sqlx::postgres::{PgPool, PgPoolOptions};
use std::time::Duration;
use redis::{Client, aio::ConnectionManager};

use crate::config::Config;

#[derive(Clone)]
pub struct AppState {
    pub db_conn_pool: PgPool,
    pub redis_conn_man: ConnectionManager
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

        Ok(AppState { db_conn_pool, redis_conn_man })

    }
}

use taskforge_api::{Settings, router};
use taskforge_db::DatabaseConfig;

#[tokio::main]
async fn main() -> Result<(), &'static str> {
    let settings = Settings::from_env()?;
    let pool = DatabaseConfig::from_env()
        .map_err(|_| "invalid database settings")?
        .lazy_pool();
    let listener = tokio::net::TcpListener::bind(settings.bind)
        .await
        .map_err(|_| "bind failed")?;
    axum::serve(listener, router(pool, settings))
        .await
        .map_err(|_| "API stopped")
}

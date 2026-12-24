//! Olobase server: REST API, PostgreSQL store, property cache.
//!
//! `main.rs` only reads the configuration and starts [`run`]; integration
//! tests build the same app with [`build`].

pub mod api;
pub mod auth;
pub mod catalog;
pub mod config;
pub mod error;
pub mod keys;
pub mod qlever;
pub mod search;
pub mod sparql;
pub mod store;
pub mod sync;

use std::sync::Arc;
use std::time::Duration;

use olobase_core::{LangTag, ValidationConfig};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;

use crate::auth::{Authenticator, StaticTokens};
use crate::catalog::Catalog;
use crate::config::Config;
use crate::qlever::Qlever;

/// Shared state of every request handler. The server keeps no other state
/// (rule 7): everything lives in PostgreSQL, the cache is rebuilt from it.
pub struct AppState {
    pub pool: PgPool,
    pub catalog: Arc<Catalog>,
    pub auth: Arc<dyn Authenticator>,
    pub validation: ValidationConfig,
    pub base_iri: String,
    pub fallback: Vec<LangTag>,
    /// Create unknown property keys on write (`OLOBASE_CREATE_PROPERTIES`).
    pub create_properties: bool,
    /// Read-only QLever client (no token) for `/sparql`.
    pub qlever: Option<Qlever>,
    /// `GET /search` (PostgreSQL in v0.1).
    pub search: Arc<dyn search::SearchIndex>,
}

/// Connects to PostgreSQL and applies migrations.
pub async fn connect(config: &Config) -> Result<PgPool, Box<dyn std::error::Error>> {
    let pool = PgPoolOptions::new()
        .max_connections(20)
        .connect(&config.database_url)
        .await?;
    sqlx::migrate!("../../migrations").run(&pool).await?;
    Ok(pool)
}

/// Starts the QLever sync worker in the background if a QLever URL and
/// token are configured. Returns whether it was started.
pub fn spawn_sync(pool: &PgPool, config: &Config) -> bool {
    let (Some(url), Some(token)) = (&config.qlever_url, &config.qlever_token) else {
        return false;
    };
    let qlever = Qlever::new(url, Some(token.clone()), Duration::from_secs(120));
    tokio::spawn(sync::run(pool.clone(), qlever, config.base_iri.clone()));
    true
}

/// Connects, applies migrations, loads the property cache and starts
/// listening for property changes. Returns the HTTP app. Does not start the
/// sync worker (see [`spawn_sync`]).
pub async fn build(config: &Config) -> Result<axum::Router, Box<dyn std::error::Error>> {
    let pool = connect(config).await?;
    Ok(build_with_pool(pool, config).await?)
}

pub async fn build_with_pool(pool: PgPool, config: &Config) -> Result<axum::Router, sqlx::Error> {
    let catalog = Arc::new(Catalog::new(&config.type_property));
    catalog.reload(&pool).await?;
    tokio::spawn(catalog::listen(pool.clone(), catalog.clone()));

    let state = Arc::new(AppState {
        search: Arc::new(search::PgSearch { pool: pool.clone() }),
        pool,
        catalog,
        auth: Arc::new(StaticTokens::new(config.tokens.clone())),
        validation: ValidationConfig {
            languages: config.languages.clone(),
        },
        base_iri: config.base_iri.clone(),
        fallback: config.fallback.clone(),
        create_properties: config.create_properties,
        qlever: config
            .qlever_url
            .as_deref()
            .map(|url| Qlever::new(url, None, Duration::from_secs(config.sparql_timeout_secs))),
    });
    Ok(api::router(state)
        .layer(cors(&config.cors_origins))
        .layer(TraceLayer::new_for_http()))
}

/// CORS for browser clients on other origins, such as the control panel.
/// Tokens travel in the `Authorization` header, not in cookies, so no
/// credentials mode is needed.
fn cors(origins: &[String]) -> CorsLayer {
    use axum::http::{HeaderName, HeaderValue, Method, header};
    let allow = if origins.iter().any(|o| o == "*") {
        AllowOrigin::any()
    } else {
        AllowOrigin::list(origins.iter().filter_map(|o| HeaderValue::from_str(o).ok()))
    };
    CorsLayer::new()
        .allow_origin(allow)
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::ACCEPT])
        .expose_headers([header::LOCATION, HeaderName::from_static("vary")])
        .max_age(Duration::from_secs(3600))
}

/// Builds the app and serves it until Ctrl-C / SIGTERM.
pub async fn run(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    let pool = connect(&config).await?;
    let app = build_with_pool(pool.clone(), &config).await?;
    if spawn_sync(&pool, &config) {
        tracing::info!("QLever sync worker started");
    } else if config.qlever_url.is_some() {
        tracing::warn!("OLOBASE_QLEVER_TOKEN is not set: no sync worker in this process");
    }
    let listener = tokio::net::TcpListener::bind(&config.listen).await?;
    tracing::info!(listen = %config.listen, "olobase listening");
    if config.tokens.is_empty() {
        tracing::warn!("OLOBASE_TOKENS is empty: the API is read-only");
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    tracing::info!("shutting down");
}

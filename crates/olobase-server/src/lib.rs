//! Olobase server: REST API, PostgreSQL store, property cache.
//!
//! `main.rs` only reads the configuration and starts [`run`]; integration
//! tests build the same app with [`build`].

pub mod ai;
pub mod api;
pub mod api_tokens;
pub mod auth;
pub mod batch;
pub mod catalog;
pub mod config;
pub mod documentation;
pub mod error;
pub mod import;
pub mod keys;
pub mod members;
pub mod notify;
pub mod oidc;
pub mod opensearch;
pub mod preferences;
pub mod proxy;
pub mod qlever;
pub mod qlever_search;
pub mod rank;
pub mod report;
pub mod search;
pub mod search_sync;
pub mod secret_box;
pub mod sparql;
pub mod store;
pub mod suggest;
pub mod sync;

use std::sync::Arc;
use std::time::Duration;

use olobase_core::{LangTag, ValidationConfig};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{DefaultPredicate, Predicate, SizeAbove};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::decompression::RequestDecompressionLayer;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;

use crate::auth::{Admin, Authenticator, Chain, LoginThrottle, StaticTokens};
use crate::catalog::Catalog;
use crate::config::{Config, SearchConfig};
use crate::qlever::Qlever;

/// Shared state of every request handler. The server keeps no other state
/// (rule 7): everything lives in PostgreSQL, the cache is rebuilt from it.
pub struct AppState {
    pub pool: PgPool,
    pub catalog: Arc<Catalog>,
    pub auth: Arc<dyn Authenticator>,
    /// The built-in admin account, for `POST /auth/login`; `None` if no
    /// password hash is configured.
    pub admin: Option<Arc<Admin>>,
    pub login_throttle: LoginThrottle,
    /// `OLOBASE_TRUSTED_PROXIES`, for the client address behind a proxy.
    pub trusted_proxies: Vec<crate::proxy::Net>,
    pub validation: ValidationConfig,
    pub base_iri: String,
    pub fallback: Vec<LangTag>,
    /// Create unknown property keys on write (`OLOBASE_CREATE_PROPERTIES`).
    pub create_properties: bool,
    /// Read-only QLever client (no token) for `/sparql`.
    pub qlever: Option<Qlever>,
    /// `GET /search`: the configured engine.
    pub search: Arc<dyn search::SearchIndex>,
    /// `postgres`, `opensearch` or `qlever`, and the search worker's consumer name.
    pub search_engine: (&'static str, Option<String>),
    /// OpenID Connect sign-in providers, managed by the admin.
    pub oidc: Arc<oidc::Oidc>,
    /// Signs session tokens (admin, and sign-ins through the server); `None`
    /// without `OLOBASE_SESSION_SECRET`.
    pub sessions: Option<Arc<auth::Sessions>>,
    /// Encrypts client secrets and users' API keys (`OLOBASE_SECRET_KEY`).
    pub secret_box: Option<secret_box::SecretBox>,
    /// Calls the language models that help with SPARQL.
    pub ai: ai::AiClient,
    /// `OLOBASE_AI_HOURLY`: requests to them per user.
    pub ai_limit: ai::AiLimit,
    /// API keys managed by the admin.
    pub api_tokens: Arc<api_tokens::ApiTokens>,
    /// `OLOBASE_PUBLIC_URL`.
    pub public_url: Option<String>,
    /// `OLOBASE_CORS_ORIGINS`: also where sign-ins may return to.
    pub cors_origins: Vec<String>,
}

impl AppState {
    /// A provider's client secret, if there is one that can be read (not
    /// after `OLOBASE_SECRET_KEY` changed).
    fn client_secret(&self, p: &oidc::Provider) -> Option<String> {
        let sealed = p.client_secret.as_ref()?;
        self.secret_box.as_ref()?.open(sealed, p.id.as_bytes())
    }

    /// Whether a sign-in through this provider can work with the server's
    /// settings.
    fn can_sign_in(&self, p: &oidc::Provider) -> bool {
        p.flow != "server"
            || (self.sessions.is_some()
                && (p.client_secret.is_none() || self.client_secret(p).is_some()))
    }
}

/// Connects to PostgreSQL and applies migrations.
pub async fn connect(config: &Config) -> Result<PgPool, Box<dyn std::error::Error>> {
    let pool = PgPoolOptions::new()
        .max_connections(20)
        .connect(&config.database_url)
        .await?;
    sqlx::migrate!("../../migrations").run(&pool).await?;
    store::run_pending_jobs(&pool).await?;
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

/// The search engine, and its indexer if it is an external one.
pub fn search_engine(
    pool: &PgPool,
    config: &Config,
) -> (
    Arc<dyn search::SearchIndex>,
    Option<Arc<dyn search::SearchIndexer>>,
) {
    let timeout = Duration::from_secs(config.search_timeout_secs);
    search_engine_for(pool, &config.search, timeout)
}

/// [`search_engine`] from the search settings alone; `timeout` is for
/// PostgreSQL search.
pub fn search_engine_for(
    pool: &PgPool,
    search: &SearchConfig,
    timeout: Duration,
) -> (
    Arc<dyn search::SearchIndex>,
    Option<Arc<dyn search::SearchIndexer>>,
) {
    match search {
        SearchConfig::Postgres => (
            Arc::new(search::PgSearch {
                pool: pool.clone(),
                timeout,
            }),
            None,
        ),
        SearchConfig::OpenSearch { url, key, index } => {
            let o = Arc::new(opensearch::OpenSearch::new(url, key.as_deref(), index));
            (o.clone(), Some(o))
        }
        SearchConfig::Qlever { url, key, index } => {
            let q = Arc::new(qlever_search::QleverSearch::new(url, key, index));
            (q.clone(), Some(q))
        }
    }
}

/// Builds the app and, with an external search engine, starts the search
/// worker (every replica may run it; one works at a time).
pub async fn build_with_pool(pool: PgPool, config: &Config) -> Result<axum::Router, sqlx::Error> {
    let (search, indexer) = search_engine(&pool, config);
    let search_consumer = indexer.as_ref().map(|i| i.consumer().to_owned());
    if let Some(indexer) = indexer {
        tokio::spawn(search_sync::run(
            pool.clone(),
            indexer,
            config.type_property.clone(),
        ));
    }
    // The words for "did you mean", whatever the engine.
    tokio::spawn(search_sync::run(
        pool.clone(),
        Arc::new(suggest::WordIndex { pool: pool.clone() }),
        config.type_property.clone(),
    ));
    let catalog = Arc::new(Catalog::new(
        &config.type_property,
        &config.subtype_property,
    ));
    catalog.reload(&pool).await?;

    let admin = config.admin.as_ref().map(|a| {
        Arc::new(Admin::new(
            a.password_hash.clone(),
            &a.session_secret,
            Duration::from_secs(a.session_ttl_secs),
            a.name.clone(),
        ))
    });
    if let Some(a) = &admin {
        a.reload(&pool).await?;
    }
    let members = members::Members::new(pool.clone());
    members.reload().await?;
    let oidc = oidc::Oidc::new(members.clone());
    oidc.reload(&pool).await?;

    let sessions = admin.as_ref().map(|a| a.sessions());
    let api_tokens = api_tokens::ApiTokens::new(pool.clone());
    api_tokens.reload().await?;
    tokio::spawn(notify::listen(
        pool.clone(),
        notify::Caches {
            catalog: catalog.clone(),
            oidc: oidc.clone(),
            api_tokens: api_tokens.clone(),
            members,
            admin: admin.clone(),
        },
    ));

    // Each tries only tokens of its own shape: session tokens (admin, then
    // external sign-ins), JWTs, then static tokens.
    let mut authenticators: Vec<Box<dyn Authenticator>> = Vec::new();
    if let Some(a) = &admin {
        authenticators.push(Box::new(a.clone()));
    }
    if let Some(s) = &sessions {
        authenticators.push(Box::new(oidc::ExternalSessions {
            sessions: s.clone(),
            oidc: oidc.clone(),
        }));
    }
    authenticators.push(Box::new(oidc.clone()));
    authenticators.push(Box::new(api_tokens.clone()));
    authenticators.push(Box::new(StaticTokens::new(config.tokens.clone())));

    let state = Arc::new(AppState {
        search,
        search_engine: (config.search.engine(), search_consumer),
        oidc,
        sessions,
        api_tokens,
        secret_box: config.secret_key.as_deref().map(secret_box::SecretBox::new),
        ai: ai::AiClient::default(),
        ai_limit: ai::AiLimit::new(config.ai_hourly),
        public_url: config.public_url.clone(),
        cors_origins: config.cors_origins.clone(),
        pool,
        catalog,
        auth: Arc::new(Chain(authenticators)),
        admin,
        trusted_proxies: config.trusted_proxies.clone(),
        login_throttle: LoginThrottle::new(
            config
                .admin
                .as_ref()
                .map(|a| a.login_limits)
                .unwrap_or_default(),
        ),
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
        // Entities change (and come back after a deletion): browsers must
        // revalidate, never reuse a stored answer such as an old 410.
        .layer(SetResponseHeaderLayer::if_not_present(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-cache"),
        ))
        // Request bodies may be compressed too (large batches). The body
        // limits count the unpacked size.
        .layer(RequestDecompressionLayer::new())
        .layer(CompressionLayer::new().compress_when(compress_when()))
        .layer(cors(&config.cors_origins))
        .layer(TraceLayer::new_for_http()))
}

/// Responses worth compressing (gzip or zstd, as the client accepts): not the
/// small ones, where it saves nothing, nor those marked `no-transform`,
/// whose lines must arrive one by one.
fn compress_when() -> impl Predicate {
    use axum::http::{Extensions, HeaderMap, StatusCode, Version, header};
    let may_transform = |_: StatusCode, _: Version, headers: &HeaderMap, _: &Extensions| {
        let control = headers.get(header::CACHE_CONTROL);
        !control.is_some_and(|c| c.as_bytes().ends_with(b"no-transform"))
    };
    DefaultPredicate::new()
        .and(SizeAbove::new(MIN_COMPRESSED))
        .and(may_transform)
}

/// Smallest response that is compressed, in bytes: about one network packet.
const MIN_COMPRESSED: u16 = 1024;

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
    if config.tokens.is_empty() && config.admin.is_none() {
        tracing::warn!(
            "neither OLOBASE_TOKENS nor OLOBASE_ADMIN_PASSWORD_HASH is set: the API is read-only"
        );
    }
    let plain: Vec<&str> = config
        .tokens
        .iter()
        .filter(|(_, t)| !t.starts_with(crate::auth::TOKEN_HASH_PREFIX))
        .map(|(n, _)| n.as_str())
        .collect();
    if !plain.is_empty() {
        tracing::warn!(
            names = %plain.join(","),
            "OLOBASE_TOKENS holds plain tokens; store `name=sha256:…` instead (olobase new-token)"
        );
    }
    // Client addresses, for the login throttle.
    let app = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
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

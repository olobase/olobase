//! Sign-in with OpenID Connect providers (API reference: authentication).
//!
//! The control panel signs people in at the provider (Authorization Code with
//! PKCE) and sends the provider's access token, a JWT. This module checks it
//! without asking the provider per request: the signature against the
//! provider's public keys (JWKS, fetched once and cached), then `iss`, `aud`
//! and `exp`. The server stays stateless.
//!
//! Providers live in the `oidc_provider` table and are managed by the
//! built-in admin. A change is announced with `NOTIFY olobase_oidc`; every
//! server copy reloads. Keys are refetched every hour, and at once (at most
//! once a minute per provider) when a token names a key the cache does not
//! have, as happens after the provider rotates its keys.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use sqlx::postgres::PgListener;
use uuid::Uuid;

use crate::auth::{Actor, AuthError, Authenticator};

/// Channel announcing provider changes.
pub const CHANNEL: &str = "olobase_oidc";
/// How often keys are refetched anyway.
const KEY_REFRESH: Duration = Duration::from_secs(3600);
/// At most one refetch per provider in this time when an unknown key turns up.
const UNKNOWN_KEY_BACKOFF: Duration = Duration::from_secs(60);
/// Clock skew allowed for `exp` and `nbf`.
const LEEWAY_SECS: u64 = 60;
/// Only asymmetric algorithms: a token signed with a shared secret (HS256)
/// could be forged by anyone who knows the public key.
const ALGORITHMS: [Algorithm; 9] = [
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

/// A provider as stored.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Provider {
    pub id: Uuid,
    pub name: String,
    pub issuer: String,
    pub audience: String,
    pub client_id: String,
    pub scopes: String,
    pub id_claim: String,
    pub name_claim: String,
    pub enabled: bool,
}

/// A provider as written by the admin; absent optional fields take their
/// defaults.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderInput {
    pub name: String,
    pub issuer: String,
    pub audience: String,
    pub client_id: String,
    pub scopes: Option<String>,
    pub id_claim: Option<String>,
    pub name_claim: Option<String>,
    pub enabled: Option<bool>,
}

impl ProviderInput {
    /// The provider with defaults filled in, or what is wrong with it.
    pub fn into_provider(self, id: Uuid) -> Result<Provider, Vec<(&'static str, String)>> {
        let mut errors = Vec::new();
        let trim = |s: String| s.trim().to_owned();
        let p = Provider {
            id,
            name: trim(self.name),
            // Kept exactly (also a trailing slash): tokens must match it.
            issuer: self.issuer.trim().to_owned(),
            audience: trim(self.audience),
            client_id: trim(self.client_id),
            scopes: self
                .scopes
                .map(trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "openid profile email".into()),
            id_claim: self
                .id_claim
                .map(trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "sub".into()),
            name_claim: self
                .name_claim
                .map(trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "name".into()),
            enabled: self.enabled.unwrap_or(true),
        };
        for (field, value) in [
            ("name", &p.name),
            ("audience", &p.audience),
            ("client_id", &p.client_id),
        ] {
            if value.is_empty() {
                errors.push((field, format!("`{field}` must not be empty")));
            } else if value.chars().count() > 200 {
                errors.push((field, format!("`{field}` is longer than 200 characters")));
            }
        }
        if let Err(e) = check_issuer(&p.issuer) {
            errors.push(("issuer", e));
        }
        if !p.scopes.split_whitespace().any(|s| s == "openid") {
            errors.push(("scopes", "`scopes` must include `openid`".into()));
        }
        if errors.is_empty() {
            Ok(p)
        } else {
            Err(errors)
        }
    }
}

/// An issuer must be https, except on this machine (development, tests).
pub fn check_issuer(issuer: &str) -> Result<(), String> {
    let local = ["http://localhost", "http://127.0.0.1", "http://[::1]"];
    let ok = issuer.starts_with("https://")
        || local.iter().any(|l| {
            issuer
                .strip_prefix(l)
                .is_some_and(|r| r.is_empty() || r.starts_with([':', '/']))
        });
    if !ok {
        return Err("`issuer` must be an https URL (http only for localhost)".into());
    }
    if issuer.chars().count() > 500 {
        return Err("`issuer` is longer than 500 characters".into());
    }
    Ok(())
}

/// The state of a provider's keys, for the admin.
#[derive(Debug, Clone, Serialize)]
pub struct KeyStatus {
    /// Keys in the cache.
    pub keys: usize,
    /// Why the last fetch failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone)]
struct Loaded {
    provider: Provider,
    keys: Option<JwkSet>,
    error: Option<String>,
}

/// Enabled providers by issuer, with their keys.
pub struct Oidc {
    http: reqwest::Client,
    providers: RwLock<Arc<HashMap<String, Loaded>>>,
    /// Last refetch triggered by an unknown key, per issuer.
    refetched: Mutex<HashMap<String, Instant>>,
}

impl Oidc {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .expect("HTTP client builds"),
            providers: RwLock::new(Arc::new(HashMap::new())),
            refetched: Mutex::new(HashMap::new()),
        })
    }

    /// Loads the enabled providers and fetches their keys. A provider that
    /// cannot be reached is kept without keys (its tokens are refused) and
    /// tried again on the next refresh.
    pub async fn reload(&self, pool: &PgPool) -> Result<usize, sqlx::Error> {
        let rows: Vec<Provider> =
            sqlx::query_as("SELECT * FROM oidc_provider WHERE enabled ORDER BY name")
                .fetch_all(pool)
                .await?;
        let mut map = HashMap::new();
        for provider in rows {
            let (keys, error) = match self.fetch_keys(&provider.issuer).await {
                Ok(k) => (Some(k), None),
                Err(e) => {
                    tracing::warn!(issuer = %provider.issuer, error = %e, "OIDC keys not loaded");
                    (None, Some(e))
                }
            };
            map.insert(
                provider.issuer.clone(),
                Loaded {
                    provider,
                    keys,
                    error,
                },
            );
        }
        let n = map.len();
        *self.providers.write().expect("oidc lock poisoned") = Arc::new(map);
        Ok(n)
    }

    /// The key status of each enabled provider, by issuer.
    pub fn status(&self) -> HashMap<String, KeyStatus> {
        let map = self.providers.read().expect("oidc lock poisoned").clone();
        map.iter()
            .map(|(issuer, l)| {
                let keys = l.keys.as_ref().map_or(0, |k| k.keys.len());
                (
                    issuer.clone(),
                    KeyStatus {
                        keys,
                        error: l.error.clone(),
                    },
                )
            })
            .collect()
    }

    /// The provider's discovery document, then its keys. Checks that the
    /// document names the same issuer, as OpenID Connect Discovery requires.
    pub async fn fetch_keys(&self, issuer: &str) -> Result<JwkSet, String> {
        #[derive(Deserialize)]
        struct Discovery {
            issuer: String,
            jwks_uri: String,
        }
        let url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let d: Discovery = self
            .get_json(&url)
            .await
            .map_err(|e| format!("discovery document {url}: {e}"))?;
        if d.issuer != issuer {
            return Err(format!(
                "the discovery document names the issuer `{}`, not `{issuer}`",
                d.issuer
            ));
        }
        let keys: JwkSet = self
            .get_json(&d.jwks_uri)
            .await
            .map_err(|e| format!("keys {}: {e}", d.jwks_uri))?;
        if keys.keys.is_empty() {
            return Err(format!("{} has no keys", d.jwks_uri));
        }
        Ok(keys)
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T, String> {
        let r = self.http.get(url).send().await.map_err(|e| e.to_string())?;
        if !r.status().is_success() {
            return Err(format!("HTTP {}", r.status()));
        }
        r.json().await.map_err(|e| e.to_string())
    }

    /// Fetches one provider's keys again, in the background, unless that
    /// was done less than a minute ago.
    fn refetch(self: &Arc<Self>, issuer: &str) {
        {
            let mut last = self.refetched.lock().expect("oidc lock poisoned");
            if last
                .get(issuer)
                .is_some_and(|t| t.elapsed() < UNKNOWN_KEY_BACKOFF)
            {
                return;
            }
            last.insert(issuer.to_owned(), Instant::now());
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let me = self.clone();
        let issuer = issuer.to_owned();
        rt.spawn(async move {
            let result = me.fetch_keys(&issuer).await;
            let mut guard = me.providers.write().expect("oidc lock poisoned");
            let mut map: HashMap<String, Loaded> = (**guard).clone();
            if let Some(l) = map.get_mut(&issuer) {
                match result {
                    Ok(k) => {
                        l.keys = Some(k);
                        l.error = None;
                    }
                    Err(e) => l.error = Some(e),
                }
            }
            *guard = Arc::new(map);
        });
    }

    /// Checks a JWT; `Ok(None)` if it is from no provider known here.
    fn verify(self: &Arc<Self>, token: &str) -> Result<Option<Actor>, AuthError> {
        #[derive(Deserialize)]
        struct Iss {
            iss: Option<String>,
        }
        let header = jsonwebtoken::decode_header(token).map_err(|_| AuthError::Invalid)?;
        // Only to pick the provider; nothing is believed before the signature is checked.
        let iss = jsonwebtoken::dangerous::insecure_decode_claims::<Iss>(token)
            .ok()
            .and_then(|c| c.iss)
            .ok_or(AuthError::Invalid)?;
        let map = self.providers.read().expect("oidc lock poisoned").clone();
        let Some(loaded) = map.get(&iss) else {
            return Err(AuthError::Invalid);
        };
        if !ALGORITHMS.contains(&header.alg) {
            return Err(AuthError::Invalid);
        }
        let jwk = loaded.keys.as_ref().and_then(|set| match &header.kid {
            Some(kid) => set.find(kid),
            None if set.keys.len() == 1 => set.keys.first(),
            None => None,
        });
        let Some(jwk) = jwk else {
            // Perhaps the provider rotated its keys.
            self.refetch(&iss);
            return Err(AuthError::Invalid);
        };
        let key = DecodingKey::from_jwk(jwk).map_err(|_| AuthError::Invalid)?;
        let p = &loaded.provider;
        let mut v = Validation::new(header.alg);
        v.set_issuer(&[&p.issuer]);
        v.set_audience(&[&p.audience]);
        v.set_required_spec_claims(&["exp", "iss", "aud"]);
        v.leeway = LEEWAY_SECS;
        v.validate_nbf = true;
        let claims =
            jsonwebtoken::decode::<serde_json::Map<String, serde_json::Value>>(token, &key, &v)
                .map_err(|_| AuthError::Invalid)?
                .claims;

        let text = |name: &str| match claims.get(name) {
            Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            Some(serde_json::Value::Number(n)) => Some(n.to_string()),
            _ => None,
        };
        let id = text(&p.id_claim).ok_or(AuthError::Invalid)?;
        let name = text(&p.name_claim)
            .or_else(|| text("preferred_username"))
            .or_else(|| text("email"))
            .unwrap_or_else(|| id.clone());
        Ok(Some(Actor {
            id: format!("oidc:{}:{id}", issuer_host(&p.issuer)),
            name,
        }))
    }
}

/// `https://login.example.org/realms/main` → `login.example.org`.
fn issuer_host(issuer: &str) -> &str {
    let rest = issuer.split_once("://").map_or(issuer, |(_, r)| r);
    rest.split('/').next().unwrap_or(rest)
}

/// A JWT has three dot-separated parts; our own tokens do not look like that.
fn looks_like_jwt(token: &str) -> bool {
    token.starts_with("eyJ") && token.split('.').count() == 3
}

impl Authenticator for Arc<Oidc> {
    /// `Ok(None)` for tokens that are not JWTs, so that the other
    /// authenticators are tried.
    fn authenticate(&self, headers: &HeaderMap) -> Result<Option<Actor>, AuthError> {
        let Some(token) = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|t| looks_like_jwt(t))
        else {
            return Ok(None);
        };
        self.verify(token)
    }
}

/// Keeps the providers up to date: reloads on every notification, every
/// hour (fresh keys), and after the listener reconnects.
pub async fn listen(pool: PgPool, oidc: Arc<Oidc>) {
    loop {
        let mut listener = match PgListener::connect_with(&pool).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "oidc listener: cannot connect, retrying");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        if let Err(e) = listener.listen(CHANNEL).await {
            tracing::warn!(error = %e, "oidc listener: LISTEN failed, retrying");
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        reload_logged(&pool, &oidc).await;
        let mut tick = tokio::time::interval(KEY_REFRESH);
        tick.tick().await; // the first tick is immediate
        loop {
            tokio::select! {
                msg = listener.try_recv() => match msg {
                    Ok(_) => reload_logged(&pool, &oidc).await,
                    Err(e) => {
                        tracing::warn!(error = %e, "oidc listener failed, reconnecting");
                        break;
                    }
                },
                _ = tick.tick() => reload_logged(&pool, &oidc).await,
            }
        }
    }
}

async fn reload_logged(pool: &PgPool, oidc: &Oidc) {
    match oidc.reload(pool).await {
        Ok(n) => tracing::debug!(providers = n, "OIDC providers reloaded"),
        Err(e) => tracing::warn!(error = %e, "OIDC providers reload failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issuers() {
        assert!(check_issuer("https://login.example.org/realms/main").is_ok());
        assert!(check_issuer("http://localhost:8180/realms/dev").is_ok());
        assert!(check_issuer("http://127.0.0.1").is_ok());
        assert!(check_issuer("http://login.example.org").is_err());
        assert!(check_issuer("http://localhost.example.org").is_err());
        assert!(check_issuer("login.example.org").is_err());
    }

    #[test]
    fn hosts() {
        assert_eq!(
            issuer_host("https://login.example.org/realms/main"),
            "login.example.org"
        );
        assert_eq!(issuer_host("http://localhost:8180"), "localhost:8180");
    }

    #[test]
    fn defaults_and_errors() {
        let input = |issuer: &str, scopes: Option<&str>| ProviderInput {
            name: " TIB ".into(),
            issuer: issuer.into(),
            audience: "olobase".into(),
            client_id: "olobase-panel".into(),
            scopes: scopes.map(Into::into),
            id_claim: None,
            name_claim: Some(" ".into()),
            enabled: None,
        };
        let p = input("https://login.example.org", None)
            .into_provider(Uuid::nil())
            .unwrap();
        assert_eq!(p.name, "TIB");
        assert_eq!(p.scopes, "openid profile email");
        assert_eq!(p.id_claim, "sub");
        assert_eq!(p.name_claim, "name");
        assert!(p.enabled);
        let e = input("http://login.example.org", Some("profile"))
            .into_provider(Uuid::nil())
            .unwrap_err();
        assert_eq!(
            e.iter().map(|(f, _)| *f).collect::<Vec<_>>(),
            ["issuer", "scopes"]
        );
    }
}

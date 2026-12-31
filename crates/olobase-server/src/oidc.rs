//! Sign-in with OpenID Connect providers and GitHub (API reference:
//! authentication).
//!
//! Two flows, chosen per provider:
//!
//! - **browser:** the client signs people in at the provider (Authorization
//!   Code with PKCE) and sends the provider's access token, a JWT. This module
//!   checks it without asking the provider per request: the signature against
//!   the provider's public keys (JWKS, fetched once and cached), then `iss`,
//!   `aud` and `exp`.
//! - **server:** the server signs people in itself (with the client secret,
//!   if there is one), reads who they are from the ID token (or, for GitHub,
//!   from its user API) and hands out its own signed session token. This works
//!   with providers whose access tokens are not JWTs (Google, ORCID) and with
//!   GitHub, which does not speak OpenID Connect.
//!
//! Either way the server stays stateless.
//!
//! One issuer is one provider, except at Microsoft, where every organisation
//! (tenant) is an issuer of its own: see [`Tenants`].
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
use uuid::Uuid;

use crate::auth::{Actor, AuthError, Authenticator, Sessions};

/// The "issuer" stored for GitHub, which has none.
pub const GITHUB_ISSUER: &str = "https://github.com";
/// How long a sign-in at the provider may take.
const LOGIN_TIMEOUT_SECS: u64 = 600;
/// Subject prefix of session tokens from external sign-ins.
const EXTERNAL_SUBJECT: &str = "ext-";

/// Microsoft's tenant of all personal accounts (outlook.com, hotmail.com, …).
const PERSONAL_TENANT: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";
/// Why another ID claim is refused with [`Tenants`].
pub const TENANTS_ID_CLAIM: &str =
    "with accounts of many organisations, only `sub` identifies a person safely";
/// What stands for the tenant in the issuer of a [`Tenants`] provider.
const TENANT: &str = "{tenantid}";

/// Channel announcing provider changes.
pub const CHANNEL: &str = "olobase_oidc";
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
    /// `oidc` or `github`.
    pub kind: String,
    /// `browser` or `server`.
    pub flow: String,
    /// Encrypted; never sent out.
    #[serde(skip)]
    pub client_secret: Option<Vec<u8>>,
    /// First sign-in: `open` (active member) or `approval` (pending).
    pub signup: String,
}

impl Provider {
    pub fn is_github(&self) -> bool {
        self.kind == "github"
    }

    pub fn server_flow(&self) -> bool {
        self.flow == "server"
    }
}

/// A provider as written by the admin; absent optional fields take their
/// defaults.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderInput {
    pub name: String,
    /// Not for GitHub.
    pub issuer: Option<String>,
    /// Defaults to the client ID in the server flow.
    pub audience: Option<String>,
    pub client_id: String,
    pub scopes: Option<String>,
    pub id_claim: Option<String>,
    pub name_claim: Option<String>,
    pub enabled: Option<bool>,
    /// `oidc` (default) or `github`.
    pub kind: Option<String>,
    /// `browser` (default for `oidc`) or `server`.
    pub flow: Option<String>,
    /// Absent: unchanged; empty: removed.
    pub client_secret: Option<String>,
    /// `approval` (default) or `open`.
    pub signup: Option<String>,
}

impl ProviderInput {
    /// The provider with defaults filled in, or what is wrong with it. The
    /// client secret is left to the caller (it is encrypted there).
    pub fn into_provider(self, id: Uuid) -> Result<Provider, Vec<(&'static str, String)>> {
        let mut errors = Vec::new();
        let trim = |s: String| s.trim().to_owned();
        let or = |v: Option<String>, d: &str| {
            v.map(trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| d.into())
        };
        let kind = or(self.kind, "oidc");
        let github = kind == "github";
        let client_id = trim(self.client_id);
        let flow = if github {
            "server".to_owned()
        } else {
            or(self.flow, "browser")
        };
        let mut audience = trim(self.audience.unwrap_or_default());
        if audience.is_empty() && flow == "server" {
            // The server flow checks ID tokens, whose audience is the client.
            audience = client_id.clone();
        }
        let p = Provider {
            id,
            name: trim(self.name),
            issuer: if github {
                GITHUB_ISSUER.into()
            } else {
                // Kept exactly (also a trailing slash): tokens must match it.
                self.issuer.unwrap_or_default().trim().to_owned()
            },
            audience,
            client_id,
            scopes: or(
                self.scopes,
                if github {
                    "read:user"
                } else {
                    "openid profile email"
                },
            ),
            id_claim: or(self.id_claim, if github { "id" } else { "sub" }),
            name_claim: or(self.name_claim, "name"),
            enabled: self.enabled.unwrap_or(true),
            kind,
            flow,
            client_secret: None,
            signup: or(self.signup, "approval"),
        };
        if !matches!(p.signup.as_str(), "open" | "approval") {
            errors.push(("signup", "`signup` must be `open` or `approval`".into()));
        }
        if !matches!(p.kind.as_str(), "oidc" | "github") {
            errors.push(("kind", "`kind` must be `oidc` or `github`".into()));
        }
        if !matches!(p.flow.as_str(), "browser" | "server") {
            errors.push(("flow", "`flow` must be `browser` or `server`".into()));
        }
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
        if !github && !p.scopes.split_whitespace().any(|s| s == "openid") {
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

/// Where to send people to sign in, and where the server gets tokens.
#[derive(Clone, Debug)]
struct Endpoints {
    authorization: String,
    token: String,
}

/// Accounts of many organisations through one provider. With the issuer
/// `https://login.microsoftonline.com/common/v2.0` (or `organizations`: no
/// personal accounts) the discovery document names the issuer
/// `https://login.microsoftonline.com/{tenantid}/v2.0`, and each token the
/// issuer of the person's own tenant, whose ID is also in the claim `tid`.
///
/// Anyone can open a tenant and write what they like into its accounts, so
/// only `sub`, which Microsoft assigns, may identify a person, and an e-mail
/// address counts only if Microsoft has checked it.
#[derive(Clone, Debug)]
pub struct Tenants {
    /// The issuer, with `{tenantid}` in place of the tenant.
    template: String,
    /// `organizations`: personal accounts are refused.
    organizations_only: bool,
    /// Which issuer each key (by `kid`) may sign for: the template, or one
    /// tenant (the keys for personal accounts).
    key_issuers: HashMap<String, String>,
}

impl Tenants {
    /// The template that belongs to a configured issuer, if the discovery
    /// document names exactly that one.
    fn new(issuer: &str, named: &str) -> Option<Self> {
        ["common", "organizations"].into_iter().find_map(|alias| {
            (named.contains(TENANT) && named.replace(TENANT, alias) == issuer).then(|| Self {
                template: named.to_owned(),
                organizations_only: alias == "organizations",
                key_issuers: HashMap::new(),
            })
        })
    }

    /// Whether a token's issuer has the form of the template.
    fn covers(&self, iss: &str) -> bool {
        self.template
            .split_once(TENANT)
            .and_then(|(before, after)| iss.strip_prefix(before)?.strip_suffix(after))
            .is_some_and(is_tenant_id)
    }

    /// Checks what the signature alone does not say: that the issuer is the
    /// tenant the token names, and that the key may sign for it.
    fn check(
        &self,
        claims: &serde_json::Map<String, serde_json::Value>,
        kid: Option<&str>,
    ) -> Result<(), String> {
        let text = |name: &str| claims.get(name).and_then(|v| v.as_str());
        let tenant = text("tid")
            .filter(|t| is_tenant_id(t))
            .ok_or("the token does not name its tenant (tid)")?;
        let issuer = self.template.replace(TENANT, tenant);
        if text("iss") != Some(issuer.as_str()) {
            return Err("the token's issuer is not its tenant".into());
        }
        if self.organizations_only && tenant == PERSONAL_TENANT {
            return Err("personal accounts are not accepted, only those of organisations".into());
        }
        match kid.and_then(|k| self.key_issuers.get(k)) {
            Some(i) if *i != self.template && *i != issuer => {
                Err("signed with a key of another tenant".into())
            }
            _ => Ok(()),
        }
    }
}

/// `9188040d-6c67-4c5b-b112-36a304b66dad`: lower case, with hyphens.
fn is_tenant_id(s: &str) -> bool {
    Uuid::parse_str(s).is_ok_and(|u| u.to_string() == s)
}

/// What a provider publishes about itself.
pub struct Fetched {
    pub keys: JwkSet,
    /// Set if the issuer stands for many tenants.
    pub tenants: Option<Tenants>,
    endpoints: Option<Endpoints>,
}

#[derive(Clone)]
struct Loaded {
    provider: Provider,
    keys: Option<JwkSet>,
    endpoints: Option<Endpoints>,
    tenants: Option<Tenants>,
    error: Option<String>,
}

impl Loaded {
    /// Takes over what was fetched; after an error, what is there stays.
    fn update(&mut self, result: Result<Fetched, String>) {
        match result {
            Ok(f) => {
                self.keys = Some(f.keys);
                self.endpoints = f.endpoints;
                self.tenants = f.tenants;
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }
}

/// Enabled providers by issuer, with their keys.
pub struct Oidc {
    http: reqwest::Client,
    /// Who may write among those who sign in.
    pub members: Arc<crate::members::Members>,
    providers: RwLock<Arc<HashMap<String, Loaded>>>,
    /// Last refetch triggered by an unknown key, per issuer.
    refetched: Mutex<HashMap<String, Instant>>,
}

impl Oidc {
    pub fn new(members: Arc<crate::members::Members>) -> Arc<Self> {
        Arc::new(Self {
            members,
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
            let mut loaded = Loaded {
                provider,
                keys: None,
                endpoints: None,
                tenants: None,
                error: None,
            };
            let issuer = loaded.provider.issuer.clone();
            if loaded.provider.is_github() {
                loaded.endpoints = Some(github_endpoints());
            } else {
                let result = self.fetch(&issuer).await;
                if let Err(e) = &result {
                    tracing::warn!(%issuer, error = %e, "OIDC keys not loaded");
                }
                loaded.update(result);
            }
            map.insert(issuer, loaded);
        }
        let n = map.len();
        *self.providers.write().expect("oidc lock poisoned") = Arc::new(map);
        Ok(n)
    }

    /// The key status of each enabled provider, by issuer.
    pub fn status(&self) -> HashMap<String, KeyStatus> {
        let map = self.providers.read().expect("oidc lock poisoned").clone();
        map.iter()
            .filter(|(_, l)| !l.provider.is_github())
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
    /// document names the same issuer, as OpenID Connect Discovery requires
    /// (or, for many tenants, its template).
    pub async fn fetch(&self, issuer: &str) -> Result<Fetched, String> {
        #[derive(Deserialize)]
        struct Discovery {
            issuer: String,
            jwks_uri: String,
            // Needed only for signing in through the server.
            authorization_endpoint: Option<String>,
            token_endpoint: Option<String>,
        }
        let url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let d: Discovery = self
            .get_json(&url)
            .await
            .map_err(|e| format!("discovery document {url}: {e}"))?;
        let mut tenants = Tenants::new(issuer, &d.issuer);
        if d.issuer != issuer && tenants.is_none() {
            return Err(format!(
                "the discovery document names the issuer `{}`, not `{issuer}`",
                d.issuer
            ));
        }
        let failed = |e: String| format!("keys {}: {e}", d.jwks_uri);
        let json: serde_json::Value = self.get_json(&d.jwks_uri).await.map_err(failed)?;
        if let Some(t) = &mut tenants {
            for key in json["keys"].as_array().into_iter().flatten() {
                if let (Some(kid), Some(issuer)) = (key["kid"].as_str(), key["issuer"].as_str()) {
                    t.key_issuers.insert(kid.to_owned(), issuer.to_owned());
                }
            }
        }
        let keys: JwkSet = serde_json::from_value(json).map_err(|e| failed(e.to_string()))?;
        if keys.keys.is_empty() {
            return Err(format!("{} has no keys", d.jwks_uri));
        }
        let endpoints = match (d.authorization_endpoint, d.token_endpoint) {
            (Some(authorization), Some(token)) => Some(Endpoints {
                authorization,
                token,
            }),
            _ => None,
        };
        Ok(Fetched {
            keys,
            tenants,
            endpoints,
        })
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
            let result = me.fetch(&issuer).await;
            let mut guard = me.providers.write().expect("oidc lock poisoned");
            let mut map: HashMap<String, Loaded> = (**guard).clone();
            if let Some(l) = map.get_mut(&issuer) {
                l.update(result);
            }
            *guard = Arc::new(map);
        });
    }

    /// Checks a JWT access token (browser flow).
    fn verify(self: &Arc<Self>, token: &str) -> Result<Option<Actor>, AuthError> {
        #[derive(Deserialize)]
        struct Iss {
            iss: Option<String>,
        }
        // Only to pick the provider; nothing is believed before the signature is checked.
        let iss = jsonwebtoken::dangerous::insecure_decode_claims::<Iss>(token)
            .ok()
            .and_then(|c| c.iss)
            .ok_or(AuthError::Invalid)?;
        let map = self.providers.read().expect("oidc lock poisoned").clone();
        // One tenant's own provider goes before one for all of them.
        let loaded = map
            .get(&iss)
            .or_else(|| {
                map.values()
                    .find(|l| l.tenants.as_ref().is_some_and(|t| t.covers(&iss)))
            })
            .ok_or(AuthError::Invalid)?;
        let claims = self
            .decode(loaded, token, &loaded.provider.audience)
            .map_err(|_| AuthError::Invalid)?;
        let p = &loaded.provider;
        let actor = actor_from_claims(p, &claims).ok_or(AuthError::Invalid)?;
        if self.members.check(&actor.id)? {
            return Ok(Some(actor));
        }
        // A first sign-in: become a member (in the background; the cache
        // has it a moment later).
        self.members.sign_in_later(
            actor.id.clone(),
            actor.name.clone(),
            verified_email(&claims, loaded.tenants.is_some()),
            p.id,
            p.signup.clone(),
        );
        if p.signup == "open" {
            Ok(Some(actor))
        } else {
            Err(AuthError::Pending)
        }
    }

    /// A JWT's claims after checking its signature, `iss`, `aud`, `exp`, `nbf`.
    fn decode(
        self: &Arc<Self>,
        loaded: &Loaded,
        token: &str,
        audience: &str,
    ) -> Result<serde_json::Map<String, serde_json::Value>, String> {
        let header = jsonwebtoken::decode_header(token).map_err(|e| e.to_string())?;
        if !ALGORITHMS.contains(&header.alg) {
            return Err(format!("algorithm {:?} is not accepted", header.alg));
        }
        let p = &loaded.provider;
        let jwk = loaded.keys.as_ref().and_then(|set| match &header.kid {
            Some(kid) => set.find(kid),
            None if set.keys.len() == 1 => set.keys.first(),
            None => None,
        });
        let Some(jwk) = jwk else {
            // Perhaps the provider rotated its keys.
            self.refetch(&p.issuer);
            return Err("signed with a key the server does not know (yet)".into());
        };
        let key = DecodingKey::from_jwk(jwk).map_err(|e| e.to_string())?;
        let mut v = Validation::new(header.alg);
        if loaded.tenants.is_none() {
            v.set_issuer(&[&p.issuer]);
        }
        v.set_audience(&[audience]);
        v.set_required_spec_claims(&["exp", "iss", "aud"]);
        v.leeway = LEEWAY_SECS;
        v.validate_nbf = true;
        let claims =
            jsonwebtoken::decode::<serde_json::Map<String, serde_json::Value>>(token, &key, &v)
                .map_err(|e| e.to_string())?
                .claims;
        if let Some(t) = &loaded.tenants {
            t.check(&claims, header.kid.as_deref())?;
            if p.id_claim != "sub" {
                return Err(TENANTS_ID_CLAIM.into());
            }
        }
        Ok(claims)
    }

    /// An enabled provider by ID.
    fn by_id(&self, id: Uuid) -> Option<Loaded> {
        let map = self.providers.read().expect("oidc lock poisoned").clone();
        map.values().find(|l| l.provider.id == id).cloned()
    }

    /// Starts a sign-in through the server: the provider's sign-in URL, and
    /// the signed cookie that carries the PKCE verifier and where to return.
    pub fn start(
        &self,
        id: Uuid,
        redirect_uri: &str,
        return_to: &str,
        sessions: &Sessions,
    ) -> Result<(String, String), String> {
        let loaded = self
            .by_id(id)
            .filter(|l| l.provider.server_flow())
            .ok_or("no such enabled provider signs in through the server")?;
        let endpoints = loaded.endpoints.as_ref().ok_or_else(|| {
            loaded.error.clone().unwrap_or_else(|| {
                "the discovery document names no authorization or token endpoint".into()
            })
        })?;
        let p = &loaded.provider;
        let login = PendingLogin {
            p: id,
            s: random_token(),
            v: random_token(),
            n: random_token(),
            r: return_to.to_owned(),
            u: redirect_uri.to_owned(),
            e: now_secs() + LOGIN_TIMEOUT_SECS,
        };
        let mut params = vec![
            ("response_type", "code".to_owned()),
            ("client_id", p.client_id.clone()),
            ("redirect_uri", redirect_uri.to_owned()),
            ("scope", p.scopes.clone()),
            ("state", login.s.clone()),
            ("code_challenge", pkce_challenge(&login.v)),
            ("code_challenge_method", "S256".to_owned()),
        ];
        if !p.is_github() {
            params.push(("nonce", login.n.clone()));
        }
        let url = reqwest::Url::parse_with_params(&endpoints.authorization, &params)
            .map_err(|e| format!("authorization endpoint: {e}"))?;
        let json = serde_json::to_string(&login).expect("serializes");
        let payload = crate::auth::hex(json.as_bytes());
        let cookie = format!("{payload}.{}", sessions.sign(&payload));
        Ok((url.into(), cookie))
    }

    /// Where to return after a sign-in, from its cookie, if the cookie is
    /// genuine and not stale; errors can then be shown there.
    pub fn pending(&self, cookie: &str, sessions: &Sessions) -> Option<PendingLogin> {
        let (payload, signature) = cookie.rsplit_once('.')?;
        if sessions.sign(payload) != signature {
            return None;
        }
        let json = unhex(payload)?;
        let login: PendingLogin = serde_json::from_slice(&json).ok()?;
        (login.e > now_secs()).then_some(login)
    }

    /// Finishes a sign-in through the server: exchanges the code, finds out
    /// who signed in, and returns a session token subject for them.
    pub async fn finish(
        self: &Arc<Self>,
        login: &PendingLogin,
        state: &str,
        code: &str,
        client_secret: Option<String>,
    ) -> Result<SignedIn, String> {
        if state != login.s {
            return Err("the sign-in does not match the one started here; try again".into());
        }
        let loaded = self
            .by_id(login.p)
            .filter(|l| l.provider.server_flow())
            .ok_or("the provider was disabled or removed meanwhile")?;
        let endpoints = loaded
            .endpoints
            .clone()
            .ok_or("the provider is not reachable")?;
        let p = &loaded.provider;
        let mut form = vec![
            ("grant_type", "authorization_code".to_owned()),
            ("code", code.to_owned()),
            ("redirect_uri", login.u.clone()),
            ("client_id", p.client_id.clone()),
            ("code_verifier", login.v.clone()),
        ];
        if let Some(secret) = client_secret {
            form.push(("client_secret", secret));
        }
        let r = self
            .http
            .post(&endpoints.token)
            .header(reqwest::header::ACCEPT, "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|e| format!("token endpoint: {e}"))?;
        let status = r.status();
        let body: serde_json::Value = r.json().await.map_err(|e| format!("token endpoint: {e}"))?;
        if !status.is_success() || body.get("error").is_some() {
            let why = body["error_description"]
                .as_str()
                .or(body["error"].as_str())
                .unwrap_or("no reason given");
            return Err(format!("the provider refused the code ({status}): {why}"));
        }
        let (actor, email) = if p.is_github() {
            let token = body["access_token"]
                .as_str()
                .ok_or("GitHub sent no access token")?;
            self.github_user(p, token).await?
        } else {
            let id_token = body["id_token"]
                .as_str()
                .ok_or("the provider sent no ID token (is `openid` among the scopes?)")?;
            let claims = self.decode(&loaded, id_token, &p.client_id)?;
            if claims.get("nonce").and_then(|n| n.as_str()) != Some(login.n.as_str()) {
                return Err("the ID token is not for this sign-in (nonce)".into());
            }
            let actor =
                actor_from_claims(p, &claims).ok_or("the ID token does not say who signed in")?;
            (actor, verified_email(&claims, loaded.tenants.is_some()))
        };
        Ok(SignedIn {
            subject: external_subject(p.id, &actor),
            actor,
            email,
            provider: p.id,
            signup: p.signup.clone(),
        })
    }

    async fn github_user(
        &self,
        p: &Provider,
        token: &str,
    ) -> Result<(Actor, Option<String>), String> {
        let user: serde_json::Value = self
            .http
            .get("https://api.github.com/user")
            .bearer_auth(token)
            .header(reqwest::header::USER_AGENT, "olobase")
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("GitHub user API: {e}"))?
            .json()
            .await
            .map_err(|e| format!("GitHub user API: {e}"))?;
        let claims = user.as_object().cloned().unwrap_or_default();
        // GitHub shows only an address the person made public (and verified).
        let email = claims
            .get("email")
            .and_then(|e| e.as_str())
            .map(str::to_owned);
        actor_from_claims(p, &claims)
            .map(|a| (a, email))
            .ok_or_else(|| "GitHub did not say who signed in".into())
    }
}

/// Who signed in through the server.
pub struct SignedIn {
    pub actor: Actor,
    pub email: Option<String>,
    pub provider: Uuid,
    pub signup: String,
    /// For the session token.
    pub subject: String,
}

/// The `email` claim, unless the provider says it is not verified. With many
/// tenants it must be known to be verified: a personal account's address, or
/// one in a domain that the tenant has proved to own (`xms_edov`).
fn verified_email(
    claims: &serde_json::Map<String, serde_json::Value>,
    tenants: bool,
) -> Option<String> {
    if claims.get("email_verified") == Some(&serde_json::Value::Bool(false)) {
        return None;
    }
    if tenants
        && claims.get("tid").and_then(|t| t.as_str()) != Some(PERSONAL_TENANT)
        && !claims.get("xms_edov").is_some_and(|v| {
            matches!(v.as_bool(), Some(true))
                || v.as_u64() == Some(1)
                || matches!(v.as_str(), Some("1" | "true"))
        })
    {
        return None;
    }
    claims
        .get("email")
        .and_then(|e| e.as_str())
        .map(str::to_owned)
}

/// What a sign-in through the server carries from start to callback, in a
/// signed cookie (short names: it is sent with the callback request).
#[derive(Debug, Serialize, Deserialize)]
pub struct PendingLogin {
    /// Provider.
    p: Uuid,
    /// `state`.
    s: String,
    /// PKCE verifier.
    v: String,
    /// `nonce`.
    n: String,
    /// Where to send the browser afterwards.
    pub r: String,
    /// `redirect_uri`, the same in both requests.
    u: String,
    /// Expiry, Unix seconds.
    e: u64,
}

impl PendingLogin {
    pub fn provider(&self) -> Uuid {
        self.p
    }
}

/// Who a token or user record names, by the provider's claims.
fn actor_from_claims(
    p: &Provider,
    claims: &serde_json::Map<String, serde_json::Value>,
) -> Option<Actor> {
    let text = |name: &str| match claims.get(name) {
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let id = text(&p.id_claim)?;
    let full = match (text("given_name"), text("family_name")) {
        (Some(g), Some(f)) => Some(format!("{g} {f}")),
        (g, f) => g.or(f),
    };
    let name = text(&p.name_claim)
        .or(full)
        .or_else(|| text("preferred_username"))
        .or_else(|| text("login"))
        .or_else(|| text("email"))
        .unwrap_or_else(|| id.clone());
    Some(Actor {
        id: format!("oidc:{}:{id}", issuer_host(&p.issuer)),
        name,
    })
}

/// The session subject of an external sign-in: provider, actor ID and name.
fn external_subject(provider: Uuid, actor: &Actor) -> String {
    let json = serde_json::json!({ "p": provider, "a": actor.id, "n": actor.name });
    format!(
        "{EXTERNAL_SUBJECT}{}",
        crate::auth::hex(json.to_string().as_bytes())
    )
}

/// Session tokens from sign-ins through the server. They stop working when
/// their provider is disabled or removed.
pub struct ExternalSessions {
    pub sessions: Arc<Sessions>,
    pub oidc: Arc<Oidc>,
}

impl Authenticator for ExternalSessions {
    fn authenticate(&self, headers: &HeaderMap) -> Result<Option<Actor>, AuthError> {
        let Some(token) = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|t| crate::auth::is_session_token(t))
        else {
            return Ok(None);
        };
        let subject = self.sessions.verify(token).ok_or(AuthError::Invalid)?;
        let hex = subject
            .strip_prefix(EXTERNAL_SUBJECT)
            .ok_or(AuthError::Invalid)?;
        #[derive(Deserialize)]
        struct Subject {
            p: Uuid,
            a: String,
            n: String,
        }
        let s: Subject = unhex(hex)
            .and_then(|j| serde_json::from_slice(&j).ok())
            .ok_or(AuthError::Invalid)?;
        if self.oidc.by_id(s.p).is_none() || !self.oidc.members.check(&s.a)? {
            // Provider removed or disabled, or no longer a member.
            return Err(AuthError::Invalid);
        }
        Ok(Some(Actor { id: s.a, name: s.n }))
    }
}

fn github_endpoints() -> Endpoints {
    Endpoints {
        authorization: "https://github.com/login/oauth/authorize".into(),
        token: "https://github.com/login/oauth/access_token".into(),
    }
}

/// 256 random bits from the OS (by way of two v4 UUIDs), URL-safe.
fn random_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// `BASE64URL(SHA256(verifier))`, without padding (RFC 7636).
fn pkce_challenge(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    base64url(&Sha256::digest(verifier.as_bytes()))
}

fn base64url(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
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
    fn many_tenants() {
        const TEMPLATE: &str = "https://login.example.org/{tenantid}/v2.0";
        const UNI: &str = "72017495-09a5-4ccf-98e0-2760843e00fd";
        let new = |issuer: &str| Tenants::new(issuer, TEMPLATE);
        // Only the two shared addresses stand for the template.
        assert!(new("https://login.example.org/consumers/v2.0").is_none());
        assert!(new("https://evil.example/common/v2.0").is_none());
        assert!(new(TEMPLATE).is_none());
        let same = "https://login.example.org/common/v2.0";
        assert!(Tenants::new(same, same).is_none());
        let mut all = new(same).unwrap();
        let organizations = new("https://login.example.org/organizations/v2.0").unwrap();

        let iss = |t: &str| TEMPLATE.replace(TENANT, t);
        assert!(all.covers(&iss(UNI)));
        assert!(!all.covers(&iss("common")));
        assert!(!all.covers(&iss(&format!("{UNI}/x"))));
        assert!(!all.covers("https://evil.example/v2.0"));

        let claims = |tid: &str, iss: String| {
            serde_json::json!({ "tid": tid, "iss": iss })
                .as_object()
                .unwrap()
                .clone()
        };
        assert!(all.check(&claims(UNI, iss(UNI)), None).is_ok());
        // Another tenant's issuer, or a tenant that is not an ID.
        assert!(all.check(&claims(UNI, iss(PERSONAL_TENANT)), None).is_err());
        assert!(all.check(&claims("common", iss("common")), None).is_err());
        assert!(all.check(&claims("", iss("")), None).is_err());
        // Personal accounts.
        let personal = claims(PERSONAL_TENANT, iss(PERSONAL_TENANT));
        assert!(all.check(&personal, None).is_ok());
        assert!(organizations.check(&personal, None).is_err());
        // Keys of one tenant sign only for it.
        all.key_issuers.insert("any".into(), TEMPLATE.into());
        all.key_issuers
            .insert("personal".into(), iss(PERSONAL_TENANT));
        assert!(all.check(&claims(UNI, iss(UNI)), Some("any")).is_ok());
        assert!(all.check(&personal, Some("personal")).is_ok());
        assert!(all.check(&claims(UNI, iss(UNI)), Some("personal")).is_err());
    }

    #[test]
    fn emails() {
        let email = |extra: serde_json::Value, tenants: bool| {
            let mut c = serde_json::json!({ "email": "a@example.org" })
                .as_object()
                .unwrap()
                .clone();
            c.extend(extra.as_object().unwrap().clone());
            verified_email(&c, tenants).is_some()
        };
        use serde_json::json;
        assert!(email(json!({}), false));
        assert!(!email(json!({ "email_verified": false }), false));
        // In a tenant of their own, anyone can enter any address.
        assert!(!email(json!({}), true));
        assert!(!email(json!({ "xms_edov": false }), true));
        assert!(email(json!({ "xms_edov": true }), true));
        assert!(email(json!({ "tid": PERSONAL_TENANT }), true));
    }

    #[test]
    fn defaults_and_errors() {
        let input = |issuer: &str, scopes: Option<&str>| ProviderInput {
            name: " TIB ".into(),
            issuer: Some(issuer.into()),
            audience: Some("olobase".into()),
            kind: None,
            flow: None,
            client_secret: None,
            signup: None,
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

    #[test]
    fn github_defaults() {
        let p = ProviderInput {
            name: "GitHub".into(),
            issuer: None,
            audience: None,
            client_id: "Iv1.abc".into(),
            scopes: None,
            id_claim: None,
            name_claim: None,
            enabled: None,
            kind: Some("github".into()),
            flow: Some("browser".into()),
            client_secret: None,
            signup: None,
        }
        .into_provider(Uuid::nil())
        .unwrap();
        assert_eq!(
            (p.issuer.as_str(), p.flow.as_str(), p.audience.as_str()),
            (GITHUB_ISSUER, "server", "Iv1.abc")
        );
        assert_eq!(
            (p.scopes.as_str(), p.id_claim.as_str()),
            ("read:user", "id")
        );
        let gh: serde_json::Map<_, _> =
            serde_json::json!({ "id": 583231, "login": "octocat", "name": null })
                .as_object()
                .unwrap()
                .clone();
        let a = actor_from_claims(&p, &gh).unwrap();
        assert_eq!(
            (a.id.as_str(), a.name.as_str()),
            ("oidc:github.com:583231", "octocat")
        );
    }

    #[test]
    fn pkce() {
        // RFC 7636, appendix B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_eq!(base64url(b"ab"), "YWI");
        assert_eq!(unhex(&crate::auth::hex(b"xyz")).unwrap(), b"xyz");
    }
}

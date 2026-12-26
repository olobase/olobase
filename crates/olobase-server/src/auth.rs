//! Authentication (API reference: authentication).
//!
//! Olobase stores no users. An [`Authenticator`] only answers "who made this
//! request?"; the answer goes into `revision.author` / `author_name`.
//! There are static tokens, the built-in admin account (one password hash,
//! signed session tokens), and sign-in through OpenID
//! Connect or GitHub (`oidc`), which ends in the same kind of session token.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::LoginLimits;
use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use sqlx::PgPool;

/// The identity of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actor {
    /// Opaque id stored in `revision.author`, e.g. `static:ayse`.
    pub id: String,
    /// Display name stored in `revision.author_name`.
    pub name: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AuthError {
    /// Credentials were sent but are not valid.
    Invalid,
    /// A valid sign-in of someone whose membership awaits an admin's approval.
    Pending,
    /// A valid sign-in of a suspended member.
    Suspended,
}

pub trait Authenticator: Send + Sync {
    /// `Ok(None)`: no credentials in the request. `Err`: invalid credentials.
    fn authenticate(&self, headers: &HeaderMap) -> Result<Option<Actor>, AuthError>;
}

/// Static bearer tokens from the configuration.
/// Static tokens for scripts and bots. Only SHA-256 digests are kept: the
/// configuration may hold `name=sha256:<hex>` (preferred) or, for
/// development, the token itself.
pub struct StaticTokens {
    tokens: Vec<(String, [u8; 32])>,
}

impl StaticTokens {
    /// `(name, token or "sha256:<hex>")` pairs, as checked by the config.
    pub fn new(tokens: Vec<(String, String)>) -> Self {
        let tokens = tokens
            .into_iter()
            .map(|(name, value)| {
                let digest = token_digest_from_config(&value).unwrap_or_else(|| sha256(&value));
                (name, digest)
            })
            .collect();
        Self { tokens }
    }
}

/// Prefix of a hashed static token in `OLOBASE_TOKENS`.
pub const TOKEN_HASH_PREFIX: &str = "sha256:";

/// The digest in a `sha256:<64 hex>` value, if it is one.
pub fn token_digest_from_config(value: &str) -> Option<[u8; 32]> {
    let hex = value.strip_prefix(TOKEN_HASH_PREFIX)?;
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

fn sha256(s: &str) -> [u8; 32] {
    use sha2::Digest;
    Sha256::digest(s.as_bytes()).into()
}

/// A new random static token and its `sha256:` form for `OLOBASE_TOKENS`.
pub fn new_static_token() -> (String, String) {
    let token = format!(
        "olobase_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let hashed = format!("{TOKEN_HASH_PREFIX}{}", hex(&sha256(&token)));
    (token, hashed)
}

impl Authenticator for StaticTokens {
    fn authenticate(&self, headers: &HeaderMap) -> Result<Option<Actor>, AuthError> {
        let Some(value) = headers.get(AUTHORIZATION) else {
            return Ok(None);
        };
        let token = value
            .to_str()
            .ok()
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or(AuthError::Invalid)?;
        // Compare against every token without stopping early, so that timing
        // does not reveal which token (or how much of it) matched.
        let digest = sha256(token);
        let mut found = None;
        for (name, expected) in &self.tokens {
            if constant_time_eq(&digest, expected) {
                found = Some(name);
            }
        }
        found
            .map(|name| {
                Some(Actor {
                    id: format!("static:{name}"),
                    name: name.clone(),
                })
            })
            .ok_or(AuthError::Invalid)
    }
}

/// Tries each authenticator in turn; the first that recognises the
/// credentials (or rejects them) decides.
pub struct Chain(pub Vec<Box<dyn Authenticator>>);

impl Authenticator for Chain {
    fn authenticate(&self, headers: &HeaderMap) -> Result<Option<Actor>, AuthError> {
        for a in &self.0 {
            if let Some(actor) = a.authenticate(headers)? {
                return Ok(Some(actor));
            }
        }
        Ok(None)
    }
}

/// The user name of the built-in admin account.
pub const ADMIN_USER: &str = "admin";
const SESSION_PREFIX: &str = "olobase-session.";

/// Signed, expiring session tokens: `olobase-session.<subject>.<expires>.<hmac>`.
/// Nothing is stored; every server copy with the same secret accepts the
/// same tokens, and changing the secret ends all sessions.
pub struct Sessions {
    secret: Vec<u8>,
    ttl: Duration,
}

impl Sessions {
    pub fn new(secret: &str, ttl: Duration) -> Self {
        Self {
            secret: secret.as_bytes().to_vec(),
            ttl,
        }
    }

    /// A new token for `subject` (no dots in it) and its expiry (Unix seconds).
    pub fn issue(&self, subject: &str) -> (String, u64) {
        self.issue_bound(subject, "")
    }

    /// [`Self::issue`], valid only together with `binding`, which is signed
    /// but not part of the token.
    fn issue_bound(&self, subject: &str, binding: &str) -> (String, u64) {
        debug_assert!(!subject.contains('.'));
        let expires = now_secs() + self.ttl.as_secs();
        let payload = format!("{subject}.{expires}");
        (
            format!(
                "{SESSION_PREFIX}{payload}.{}",
                self.sign_bound(&payload, binding)
            ),
            expires,
        )
    }

    /// The subject of a valid, unexpired token.
    pub fn verify(&self, token: &str) -> Option<String> {
        self.verify_bound(token, "")
    }

    fn verify_bound(&self, token: &str, binding: &str) -> Option<String> {
        let rest = token.strip_prefix(SESSION_PREFIX)?;
        let (payload, signature) = rest.rsplit_once('.')?;
        if !constant_time_eq(
            self.sign_bound(payload, binding).as_bytes(),
            signature.as_bytes(),
        ) {
            return None;
        }
        let (subject, expires) = payload.rsplit_once('.')?;
        let expires: u64 = expires.parse().ok()?;
        (expires > now_secs()).then(|| subject.to_owned())
    }

    fn sign_bound(&self, payload: &str, binding: &str) -> String {
        if binding.is_empty() {
            self.sign(payload)
        } else {
            self.sign(&format!("{payload}\n{binding}"))
        }
    }

    /// HMAC-SHA256 of `payload` with the session secret, hex.
    pub fn sign(&self, payload: &str) -> String {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.secret).expect("HMAC takes any key length");
        mac.update(payload.as_bytes());
        hex(&mac.finalize().into_bytes())
    }
}

/// Whether a bearer token is a session token (admin or external sign-in).
pub fn is_session_token(token: &str) -> bool {
    token.starts_with(SESSION_PREFIX)
}

/// Channel announcing a changed admin password.
pub const ADMIN_CHANNEL: &str = "olobase_admin_password";
/// Shortest admin password, in characters.
pub const MIN_PASSWORD: usize = 12;

/// The built-in admin account. Its argon2id password hash comes from the
/// configuration, or from the database once the password was changed through
/// the API. Its sessions are [`Sessions`] tokens with the subject `admin`,
/// signed together with the hash: a new password ends them all.
pub struct Admin {
    /// The hash in the configuration.
    configured: String,
    /// The hash in effect.
    hash: RwLock<String>,
    sessions: std::sync::Arc<Sessions>,
    /// Display name in revisions.
    name: String,
}

impl Admin {
    pub fn new(hash: String, secret: &str, ttl: Duration, name: String) -> Self {
        Self {
            configured: hash.clone(),
            hash: RwLock::new(hash),
            sessions: std::sync::Arc::new(Sessions::new(secret, ttl)),
            name,
        }
    }

    /// The signer of admin sessions, shared with external sign-ins.
    pub fn sessions(&self) -> std::sync::Arc<Sessions> {
        self.sessions.clone()
    }

    fn hash(&self) -> String {
        self.hash.read().expect("admin lock poisoned").clone()
    }

    /// Reads the password in effect: a changed one counts only while the
    /// configuration still has the hash that it replaced.
    pub async fn reload(&self, pool: &PgPool) -> Result<usize, sqlx::Error> {
        let changed: Option<String> =
            sqlx::query_scalar("SELECT hash FROM admin_password WHERE replaces = $1")
                .bind(sha256(&self.configured).as_slice())
                .fetch_optional(pool)
                .await?;
        let n = usize::from(changed.is_some());
        *self.hash.write().expect("admin lock poisoned") =
            changed.unwrap_or_else(|| self.configured.clone());
        Ok(n)
    }

    /// Stores the hash of a new password and announces it to every server copy.
    pub async fn change_password(&self, pool: &PgPool, hash: &str) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "INSERT INTO admin_password (hash, replaces) VALUES ($1, $2)
             ON CONFLICT (only_row) DO UPDATE
             SET hash = excluded.hash, replaces = excluded.replaces, changed_at = now()",
        )
        .bind(hash)
        .bind(sha256(&self.configured).as_slice())
        .execute(&mut *tx)
        .await?;
        sqlx::query("SELECT pg_notify($1, '')")
            .bind(ADMIN_CHANNEL)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.reload(pool).await?;
        Ok(())
    }

    /// Checks a user name and password; the hash they fit, if they are right.
    /// Slow on purpose (argon2): call it off the async runtime.
    pub fn check_password(&self, user: &str, password: &str) -> Option<String> {
        let stored = self.hash();
        let password_ok = Argon2::default()
            .verify_password(password.as_bytes(), &PasswordHash::new(&stored).ok()?)
            .is_ok();
        (constant_time_eq(user.as_bytes(), ADMIN_USER.as_bytes()) && password_ok).then_some(stored)
    }

    /// A new session token and its expiry (Unix seconds), good as long as
    /// `hash` is the password in effect.
    pub fn issue(&self, hash: &str) -> (String, u64) {
        self.sessions.issue_bound(ADMIN_USER, hash)
    }

    /// The actor of a valid, unexpired admin session token.
    fn verify(&self, token: &str) -> Option<Actor> {
        (self.sessions.verify_bound(token, &self.hash())? == ADMIN_USER).then(|| Actor {
            id: ADMIN_USER.into(),
            name: self.name.clone(),
        })
    }
}

impl Authenticator for Admin {
    /// `Ok(None)` for tokens that are not admin session tokens, so that the
    /// next authenticators are tried (external sessions, static tokens).
    fn authenticate(&self, headers: &HeaderMap) -> Result<Option<Actor>, AuthError> {
        let Some(token) = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|t| t.starts_with(SESSION_PREFIX))
        else {
            return Ok(None);
        };
        match self.verify(token) {
            Some(actor) => Ok(Some(actor)),
            // Validly signed for someone else: an external sign-in.
            None if self.sessions.verify(token).is_some() => Ok(None),
            None => Err(AuthError::Invalid),
        }
    }
}

/// The login route and the authenticator chain share one [`Admin`].
impl Authenticator for std::sync::Arc<Admin> {
    fn authenticate(&self, headers: &HeaderMap) -> Result<Option<Actor>, AuthError> {
        self.as_ref().authenticate(headers)
    }
}

/// An argon2id hash (PHC string) of a password, for `OLOBASE_ADMIN_PASSWORD_HASH`.
pub fn hash_password(password: &str) -> Result<String, String> {
    // 16 random bytes from the OS, by way of a v4 UUID (no extra RNG crate).
    let salt =
        SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes()).map_err(|e| e.to_string())?;
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| e.to_string())
}

/// Whether a string is a password hash this server can check.
pub fn is_password_hash(s: &str) -> bool {
    PasswordHash::new(s).is_ok_and(|h| h.algorithm.as_str() == "argon2id")
}

/// Login protection per client address, in memory, per server process:
/// a rate limit on all attempts and a lockout after wrong passwords in a row.
pub struct LoginThrottle {
    limits: LoginLimits,
    clients: Mutex<HashMap<IpAddr, Client>>,
}

#[derive(Clone, Copy)]
struct Client {
    /// Start of the current one-minute rate window and attempts in it.
    window: Instant,
    attempts: u32,
    /// Wrong passwords in a row, and when the last one was.
    failures: u32,
    last_failure: Instant,
    locked_until: Option<Instant>,
}

impl LoginThrottle {
    const MINUTE: Duration = Duration::from_secs(60);

    pub fn new(limits: LoginLimits) -> Self {
        LoginThrottle {
            limits,
            clients: Mutex::default(),
        }
    }

    fn lockout(&self) -> Duration {
        Duration::from_secs(self.limits.lockout_secs)
    }

    /// Records an attempt. `Err(seconds)` when the address must wait.
    pub fn attempt(&self, ip: IpAddr) -> Result<(), u64> {
        self.attempt_at(ip, Instant::now())
    }

    fn attempt_at(&self, ip: IpAddr, now: Instant) -> Result<(), u64> {
        let mut map = self.clients.lock().unwrap();
        // Forget idle clients so the map cannot grow without bound.
        let keep = self.lockout().max(Self::MINUTE);
        map.retain(|_, c| {
            c.locked_until.is_some_and(|t| t > now)
                || now.duration_since(c.window) < keep
                || (c.failures > 0 && now.duration_since(c.last_failure) < keep)
        });
        let c = map.entry(ip).or_insert(Client {
            window: now,
            attempts: 0,
            failures: 0,
            last_failure: now,
            locked_until: None,
        });
        if let Some(until) = c.locked_until {
            if until > now {
                return Err(wait(until - now));
            }
            c.locked_until = None;
        }
        if now.duration_since(c.window) >= Self::MINUTE {
            c.window = now;
            c.attempts = 0;
        }
        if c.attempts >= self.limits.per_minute {
            return Err(wait(Self::MINUTE - now.duration_since(c.window)));
        }
        c.attempts += 1;
        Ok(())
    }

    pub fn failed(&self, ip: IpAddr) {
        self.failed_at(ip, Instant::now());
    }

    fn failed_at(&self, ip: IpAddr, now: Instant) {
        let lockout = self.lockout();
        let mut map = self.clients.lock().unwrap();
        let Some(c) = map.get_mut(&ip) else { return };
        // A long pause starts the count again.
        if c.failures > 0 && now.duration_since(c.last_failure) >= lockout {
            c.failures = 0;
        }
        c.failures += 1;
        c.last_failure = now;
        if c.failures >= self.limits.max_failures {
            c.failures = 0;
            c.locked_until = Some(now + lockout);
        }
    }

    pub fn succeeded(&self, ip: IpAddr) {
        if let Some(c) = self.clients.lock().unwrap().get_mut(&ip) {
            c.failures = 0;
        }
    }
}

fn wait(d: Duration) -> u64 {
    d.as_secs_f64().ceil().max(1.0) as u64
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(v: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, v.parse().unwrap());
        h
    }

    #[test]
    fn static_tokens() {
        let (bot_token, bot_hash) = new_static_token();
        let auth = StaticTokens::new(vec![
            ("ayse".into(), "0123456789abcdef".into()),
            ("bot".into(), bot_hash),
        ]);
        assert_eq!(
            auth.authenticate(&headers(&format!("Bearer {bot_token}"))),
            Ok(Some(Actor {
                id: "static:bot".into(),
                name: "bot".into()
            }))
        );
        assert_eq!(auth.authenticate(&HeaderMap::new()), Ok(None));
        assert_eq!(
            auth.authenticate(&headers("Bearer 0123456789abcdef")),
            Ok(Some(Actor {
                id: "static:ayse".into(),
                name: "ayse".into()
            }))
        );
        assert_eq!(
            auth.authenticate(&headers("Bearer wrong")),
            Err(AuthError::Invalid)
        );
        assert_eq!(
            auth.authenticate(&headers("Basic xyz")),
            Err(AuthError::Invalid)
        );
    }

    fn admin() -> Admin {
        let hash = hash_password("correct horse battery").unwrap();
        Admin::new(
            hash,
            "s3cret-s3cret-s3cret-s3cret-s3cret",
            Duration::from_secs(60),
            "Admin".into(),
        )
    }

    #[test]
    fn admin_password_and_sessions() {
        let a = admin();
        let hash = a.hash();
        assert!(is_password_hash(&hash));
        assert_eq!(
            a.check_password("admin", "correct horse battery"),
            Some(hash.clone())
        );
        assert_eq!(a.check_password("admin", "wrong"), None);
        assert_eq!(a.check_password("root", "correct horse battery"), None);

        let (token, _) = a.issue(&a.hash());
        let actor = a
            .authenticate(&headers(&format!("Bearer {token}")))
            .unwrap()
            .unwrap();
        assert_eq!(actor.id, "admin");
        assert_eq!(actor.name, "Admin");

        // Not a session token: left to the next authenticator.
        assert_eq!(
            a.authenticate(&headers("Bearer 0123456789abcdef")),
            Ok(None)
        );
        // Tampered, or signed with another secret.
        let forged = token.replace("admin.", "admin.9");
        assert_eq!(
            a.authenticate(&headers(&format!("Bearer {forged}"))),
            Err(AuthError::Invalid)
        );
        let other = Admin::new(
            hash.clone(),
            "another-secret-another-secret-xx",
            Duration::from_secs(60),
            "x".into(),
        );
        assert_eq!(
            other.authenticate(&headers(&format!("Bearer {token}"))),
            Err(AuthError::Invalid)
        );
        // Expired.
        let expired = Admin::new(
            hash.clone(),
            "s3cret-s3cret-s3cret-s3cret-s3cret",
            Duration::ZERO,
            "x".into(),
        );
        let (old, _) = expired.issue(&hash);
        assert_eq!(
            a.authenticate(&headers(&format!("Bearer {old}"))),
            Err(AuthError::Invalid)
        );
    }

    #[test]
    fn a_new_password_ends_admin_sessions() {
        let a = admin();
        let (token, _) = a.issue(&a.hash());
        *a.hash.write().unwrap() = hash_password("another long password").unwrap();
        assert_eq!(
            a.authenticate(&headers(&format!("Bearer {token}"))),
            Err(AuthError::Invalid)
        );
        // Signed without the password hash: not an admin session.
        let (unbound, _) = a.sessions.issue(ADMIN_USER);
        assert_eq!(
            a.authenticate(&headers(&format!("Bearer {unbound}"))),
            Ok(None),
            "left to the external sessions, which refuse this subject"
        );
        // External sign-ins do not depend on the admin's password.
        let (external, _) = a.sessions.issue("ext-00");
        assert_eq!(
            a.authenticate(&headers(&format!("Bearer {external}"))),
            Ok(None)
        );
    }

    #[test]
    fn chain_tries_session_then_static() {
        let a = std::sync::Arc::new(admin());
        let (token, _) = a.issue(&a.hash());
        let chain = Chain(vec![
            Box::new(a.clone()),
            Box::new(StaticTokens::new(vec![(
                "bot".into(),
                "0123456789abcdef".into(),
            )])),
        ]);
        assert_eq!(
            chain
                .authenticate(&headers(&format!("Bearer {token}")))
                .unwrap()
                .unwrap()
                .id,
            "admin"
        );
        assert_eq!(
            chain
                .authenticate(&headers("Bearer 0123456789abcdef"))
                .unwrap()
                .unwrap()
                .id,
            "static:bot"
        );
        assert_eq!(
            chain.authenticate(&headers("Bearer nope")),
            Err(AuthError::Invalid)
        );
    }

    #[test]
    fn throttle_locks_after_failures() {
        let t = LoginThrottle::new(LoginLimits {
            max_failures: 3,
            lockout_secs: 300,
            per_minute: 100,
        });
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let now = Instant::now();
        for _ in 0..3 {
            assert_eq!(t.attempt_at(ip, now), Ok(()));
            t.failed_at(ip, now);
        }
        assert_eq!(t.attempt_at(ip, now), Err(300));
        assert_eq!(t.attempt_at("192.0.2.2".parse().unwrap(), now), Ok(()));
        let later = now + Duration::from_secs(301);
        assert_eq!(t.attempt_at(ip, later), Ok(()));
        // A success clears the count of wrong passwords.
        t.failed_at(ip, later);
        t.failed_at(ip, later);
        t.succeeded(ip);
        t.failed_at(ip, later);
        assert_eq!(t.attempt_at(ip, later), Ok(()));
    }

    #[test]
    fn rate_limit_counts_every_attempt() {
        let t = LoginThrottle::new(LoginLimits {
            max_failures: 100,
            lockout_secs: 300,
            per_minute: 2,
        });
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let now = Instant::now();
        assert_eq!(t.attempt_at(ip, now), Ok(()));
        assert_eq!(t.attempt_at(ip, now), Ok(()));
        assert_eq!(t.attempt_at(ip, now + Duration::from_secs(20)), Err(40));
        assert_eq!(t.attempt_at(ip, now + Duration::from_secs(60)), Ok(()));
    }
}

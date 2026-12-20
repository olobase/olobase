//! Authentication (docs/ARCHITECTURE.md §10a).
//!
//! Olobase stores no users. An [`Authenticator`] only answers "who made this
//! request?"; the answer goes into `revision.author` / `author_name`.
//! v0.1 has static tokens; OIDC and the proxy header come in v0.2.

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;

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
}

pub trait Authenticator: Send + Sync {
    /// `Ok(None)`: no credentials in the request. `Err`: invalid credentials.
    fn authenticate(&self, headers: &HeaderMap) -> Result<Option<Actor>, AuthError>;
}

/// Static bearer tokens from the configuration.
pub struct StaticTokens {
    tokens: Vec<(String, String)>,
}

impl StaticTokens {
    pub fn new(tokens: Vec<(String, String)>) -> Self {
        Self { tokens }
    }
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
        let mut found = None;
        for (name, expected) in &self.tokens {
            if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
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
        let auth = StaticTokens::new(vec![("ayse".into(), "0123456789abcdef".into())]);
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
}

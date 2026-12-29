//! Configuration from environment variables.
//!
//! | Variable              | Default                 | Meaning                                         |
//! |-----------------------|-------------------------|-------------------------------------------------|
//! | `DATABASE_URL`        | (required)              | PostgreSQL connection string                    |
//! | `OLOBASE_LISTEN`      | `0.0.0.0:8080`          | HTTP listen address                             |
//! | `OLOBASE_BASE_IRI`    | `http://localhost:8080` | Base of the installation's RDF IRIs             |
//! | `OLOBASE_LANGUAGES`   | (empty = all)           | Accepted content languages, comma-separated     |
//! | `OLOBASE_FALLBACK`    | `en`                    | Default language fallback chain, comma-separated|
//! | `OLOBASE_TOKENS`      | (empty = read-only)     | Static write tokens: `name=sha256:<hex>` (from `olobase new-token`) or `name=token`, comma-separated |
//! | `OLOBASE_QLEVER_URL`  | (unset = no SPARQL)     | QLever endpoint, e.g. `http://qlever:7019`      |
//! | `OLOBASE_QLEVER_TOKEN`| (unset = no worker)     | QLever access token; enables the sync worker    |
//! | `OLOBASE_SPARQL_TIMEOUT` | `60`                 | Seconds `/sparql` waits for QLever to go on     |
//! | `OLOBASE_CREATE_PROPERTIES` | `true`            | Create unknown property keys on write           |
//! | `OLOBASE_TYPE_PROPERTY` | `instance_of`         | Key of the property schemas select items by     |
//! | `OLOBASE_CORS_ORIGINS` | (empty = none)         | Browser origins allowed to call the API, comma-separated, or `*` |
//! | `OLOBASE_TRUSTED_PROXIES` | (empty = none)      | Reverse proxies whose `X-Forwarded-For` is believed: addresses or CIDR networks, comma-separated |
//! | `OLOBASE_PUBLIC_URL`  | (from the `Host` header) | Address of this server as browsers reach it; sign-in providers send people back to it |
//! | `OLOBASE_SECRET_KEY`  | (unset)                 | Encrypts sign-in providers' client secrets and users' API keys for language models in the database; at least 32 characters |
//! | `OLOBASE_AI_HOURLY`   | `60`                    | Requests for help with SPARQL (`/ai/sparql`) per user and hour |
//! | `OLOBASE_SEARCH`      | `postgres`              | Search engine: `postgres`, `opensearch` or `qlever` (experimental) |
//! | `OLOBASE_SEARCH_URL`  | (required for an engine) | Engine address, e.g. `https://opensearch:9200`, `http://qlever-search:7019` |
//! | `OLOBASE_SEARCH_KEY`  | (unset)                 | OpenSearch: `user:password`; QLever: access token |
//! | `OLOBASE_SEARCH_INDEX`| `olobase`               | Index name: lower-case letters, digits, `-` and `_` |
//! | `OLOBASE_SEARCH_TIMEOUT` | `10`                 | Seconds one search in PostgreSQL may take (1 to 3600) |

use std::collections::BTreeSet;

use olobase_core::LangTag;

#[derive(Debug, Clone)]
pub struct Config {
    pub database_url: String,
    pub listen: String,
    pub base_iri: String,
    pub languages: BTreeSet<LangTag>,
    pub fallback: Vec<LangTag>,
    /// `(name, token)` pairs.
    pub tokens: Vec<(String, String)>,
    pub qlever_url: Option<String>,
    /// Only the sync worker uses it (rule 1).
    pub qlever_token: Option<String>,
    pub sparql_timeout_secs: u64,
    /// Whether a write that uses an unknown property key creates the property.
    pub create_properties: bool,
    /// Key of the type property: schemas apply to items by its values.
    pub type_property: String,
    /// Key of the property that says a type is a subtype of another; for
    /// schemas that include subtypes.
    pub subtype_property: String,
    /// Origins allowed by CORS (`https://panel.example.org`); `["*"]` for any.
    pub cors_origins: Vec<String>,
    /// Reverse proxies whose `X-Forwarded-For` header is believed.
    pub trusted_proxies: Vec<crate::proxy::Net>,
    /// The built-in admin account, if a password hash is configured.
    pub admin: Option<AdminConfig>,
    /// `https://data.example.org`: this server as browsers reach it.
    pub public_url: Option<String>,
    /// Requests to language models per user and hour.
    pub ai_hourly: usize,
    /// Encrypts client secrets of sign-in providers and models' API keys.
    pub secret_key: Option<String>,
    /// The search engine.
    pub search: SearchConfig,
    /// How long one search in PostgreSQL may take.
    pub search_timeout_secs: u64,
}

/// Where `GET /search` looks (user guide: operations/search).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SearchConfig {
    /// PostgreSQL: no extra service, no indexing worker.
    #[default]
    Postgres,
    /// OpenSearch, kept up to date by the search worker. `key` is
    /// `user:password` (basic authentication).
    OpenSearch {
        url: String,
        key: Option<String>,
        index: String,
    },
    /// QLever (experimental), kept up to date by the search worker. Meant
    /// for an instance of its own: `/sparql` would show the search triples.
    /// `key` is the access token for updates.
    Qlever {
        url: String,
        key: String,
        index: String,
    },
}

impl SearchConfig {
    /// `postgres`, `opensearch` or `qlever`.
    pub fn engine(&self) -> &'static str {
        match self {
            SearchConfig::Postgres => "postgres",
            SearchConfig::OpenSearch { .. } => "opensearch",
            SearchConfig::Qlever { .. } => "qlever",
        }
    }
}

fn search_config(
    var: impl Fn(&'static str) -> Option<String>,
) -> Result<SearchConfig, ConfigError> {
    let engine = var("OLOBASE_SEARCH").unwrap_or_else(|| "postgres".into());
    match engine.trim() {
        "postgres" => Ok(SearchConfig::Postgres),
        engine @ ("opensearch" | "qlever") => {
            let url = var("OLOBASE_SEARCH_URL").ok_or(ConfigError::Invalid {
                var: "OLOBASE_SEARCH_URL",
                message: format!(
                    "required with OLOBASE_SEARCH={engine}, e.g. {}",
                    match engine {
                        "opensearch" => "http://opensearch:9200",
                        _ => "http://qlever-search:7019",
                    }
                ),
            })?;
            let index = var("OLOBASE_SEARCH_INDEX").unwrap_or_else(|| "olobase".into());
            // Both engines accept these; OpenSearch wants lower case.
            if index.is_empty()
                || index.len() > 200
                || index.starts_with(['-', '_'])
                || !index
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
            {
                return Err(ConfigError::Invalid {
                    var: "OLOBASE_SEARCH_INDEX",
                    message: "expected lower-case letters, digits, `-` and `_`".into(),
                });
            }
            let (url, key) = (url.trim().to_owned(), var("OLOBASE_SEARCH_KEY"));
            if engine == "opensearch" {
                if key.as_deref().is_some_and(|k| !k.contains(':')) {
                    return Err(ConfigError::Invalid {
                        var: "OLOBASE_SEARCH_KEY",
                        message: "expected `user:password` for OpenSearch".into(),
                    });
                }
                Ok(SearchConfig::OpenSearch { url, key, index })
            } else {
                let key = key.ok_or(ConfigError::Invalid {
                    var: "OLOBASE_SEARCH_KEY",
                    message: "required with OLOBASE_SEARCH=qlever: its access token".into(),
                })?;
                Ok(SearchConfig::Qlever { url, key, index })
            }
        }
        other => Err(ConfigError::Invalid {
            var: "OLOBASE_SEARCH",
            message: format!(
                "unknown search engine `{other}`; expected `postgres`, `opensearch` or `qlever`"
            ),
        }),
    }
}

/// The built-in admin account (API reference: authentication).
#[derive(Debug, Clone)]
pub struct AdminConfig {
    /// argon2id PHC string (`OLOBASE_ADMIN_PASSWORD_HASH`).
    pub password_hash: String,
    /// Key that signs session tokens (`OLOBASE_SESSION_SECRET`).
    pub session_secret: String,
    pub session_ttl_secs: u64,
    /// Display name in revisions (`OLOBASE_ADMIN_NAME`).
    pub name: String,
    pub login_limits: LoginLimits,
}

/// Protection of `POST /auth/login` against password guessing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginLimits {
    /// Wrong passwords in a row from one address before it is locked out
    /// (`OLOBASE_LOGIN_MAX_FAILURES`, default 5).
    pub max_failures: u32,
    /// How long the lockout lasts (`OLOBASE_LOGIN_LOCKOUT`, seconds, default 300).
    pub lockout_secs: u64,
    /// Attempts per minute from one address, right or wrong
    /// (`OLOBASE_LOGIN_RATE`, default 10).
    pub per_minute: u32,
}

impl Default for LoginLimits {
    fn default() -> Self {
        LoginLimits {
            max_failures: 5,
            lockout_secs: 300,
            per_minute: 10,
        }
    }
}

/// A setting that names a property by its key.
fn key_var(value: Option<String>, var: &'static str, default: &str) -> Result<String, ConfigError> {
    let key = value.as_deref().map_or(default, str::trim);
    if olobase_core::validate::is_valid_key(key) {
        Ok(key.to_owned())
    } else {
        Err(ConfigError::Invalid {
            var,
            message: format!("expected a property key, e.g. `{default}`"),
        })
    }
}

fn number_var<T: std::str::FromStr + PartialOrd + Copy>(
    value: Option<String>,
    var: &'static str,
    default: T,
    range: std::ops::RangeInclusive<T>,
    what: &str,
) -> Result<T, ConfigError> {
    match value {
        None => Ok(default),
        Some(v) => {
            v.trim()
                .parse()
                .ok()
                .filter(|n| range.contains(n))
                .ok_or(ConfigError::Invalid {
                    var,
                    message: what.into(),
                })
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0} is not set")]
    Missing(&'static str),
    #[error("{var}: {message}")]
    Invalid { var: &'static str, message: String },
}

/// The origin of a panel's address: `https://example.org` of
/// `https://example.org/olobase/`. Browsers send only that.
fn origin(address: &str) -> Option<String> {
    let url = reqwest::Url::parse(address).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let var = |name| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let langs =
            |name: &'static str, value: Option<String>| -> Result<Vec<LangTag>, ConfigError> {
                value
                    .unwrap_or_default()
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        s.parse()
                            .map_err(|e: olobase_core::ParseError| ConfigError::Invalid {
                                var: name,
                                message: e.to_string(),
                            })
                    })
                    .collect()
            };

        let tokens = var("OLOBASE_TOKENS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|pair| match pair.split_once('=') {
                Some((name, token))
                    if !name.trim().is_empty()
                        && (crate::auth::token_digest_from_config(token.trim()).is_some()
                            || (!token.trim().starts_with(crate::auth::TOKEN_HASH_PREFIX)
                                && token.trim().len() >= 16)) =>
                {
                    Ok((name.trim().to_owned(), token.trim().to_owned()))
                }
                _ => Err(ConfigError::Invalid {
                    var: "OLOBASE_TOKENS",
                    message: "expected `name=sha256:<64 hex>` (see `olobase new-token`) or \
                              `name=token` with tokens of at least 16 characters"
                        .into(),
                }),
            })
            .collect::<Result<_, _>>()?;

        let admin = match var("OLOBASE_ADMIN_PASSWORD_HASH") {
            None => None,
            Some(hash) => {
                let hash = hash.trim().to_owned();
                if !crate::auth::is_password_hash(&hash) {
                    return Err(ConfigError::Invalid {
                        var: "OLOBASE_ADMIN_PASSWORD_HASH",
                        message:
                            "expected an argon2id hash, as printed by `olobase admin-password`"
                                .into(),
                    });
                }
                let session_secret = var("OLOBASE_SESSION_SECRET")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| s.len() >= 32)
                    .ok_or(ConfigError::Invalid {
                        var: "OLOBASE_SESSION_SECRET",
                        message: "at least 32 characters are required when \
                                  OLOBASE_ADMIN_PASSWORD_HASH is set (e.g. `openssl rand -hex 32`)"
                            .into(),
                    })?;
                let session_ttl_secs = match var("OLOBASE_SESSION_TTL") {
                    None => 2 * 3600,
                    Some(v) => v
                        .trim()
                        .parse()
                        .ok()
                        .filter(|n| (300..=30 * 86400).contains(n))
                        .ok_or(ConfigError::Invalid {
                            var: "OLOBASE_SESSION_TTL",
                            message: "expected seconds, between 300 and 2592000 (30 days)".into(),
                        })?,
                };
                let login_limits = LoginLimits {
                    max_failures: number_var(
                        var("OLOBASE_LOGIN_MAX_FAILURES"),
                        "OLOBASE_LOGIN_MAX_FAILURES",
                        5,
                        1..=100,
                        "expected a number between 1 and 100",
                    )?,
                    lockout_secs: number_var(
                        var("OLOBASE_LOGIN_LOCKOUT"),
                        "OLOBASE_LOGIN_LOCKOUT",
                        300,
                        10..=86400,
                        "expected seconds, between 10 and 86400 (one day)",
                    )?,
                    per_minute: number_var(
                        var("OLOBASE_LOGIN_RATE"),
                        "OLOBASE_LOGIN_RATE",
                        10,
                        1..=600,
                        "expected attempts per minute, between 1 and 600",
                    )?,
                };
                Some(AdminConfig {
                    login_limits,
                    password_hash: hash,
                    session_secret,
                    session_ttl_secs,
                    name: var("OLOBASE_ADMIN_NAME")
                        .map(|n| n.trim().to_owned())
                        .unwrap_or_else(|| "admin".into()),
                })
            }
        };

        Ok(Config {
            search: search_config(var)?,
            admin,
            database_url: var("DATABASE_URL").ok_or(ConfigError::Missing("DATABASE_URL"))?,
            listen: var("OLOBASE_LISTEN").unwrap_or_else(|| "0.0.0.0:8080".into()),
            base_iri: var("OLOBASE_BASE_IRI").unwrap_or_else(|| "http://localhost:8080".into()),
            languages: langs("OLOBASE_LANGUAGES", var("OLOBASE_LANGUAGES"))?
                .into_iter()
                .collect(),
            fallback: langs(
                "OLOBASE_FALLBACK",
                var("OLOBASE_FALLBACK").or(Some("en".into())),
            )?,
            tokens,
            qlever_url: var("OLOBASE_QLEVER_URL"),
            qlever_token: var("OLOBASE_QLEVER_TOKEN"),
            sparql_timeout_secs: match var("OLOBASE_SPARQL_TIMEOUT") {
                None => 60,
                Some(v) => v
                    .parse()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or(ConfigError::Invalid {
                        var: "OLOBASE_SPARQL_TIMEOUT",
                        message: "expected a positive number of seconds".into(),
                    })?,
            },
            search_timeout_secs: number_var(
                var("OLOBASE_SEARCH_TIMEOUT"),
                "OLOBASE_SEARCH_TIMEOUT",
                10,
                1..=3600,
                "expected seconds, between 1 and 3600",
            )?,
            ai_hourly: number_var(
                var("OLOBASE_AI_HOURLY"),
                "OLOBASE_AI_HOURLY",
                60,
                1..=10_000,
                "expected requests per hour, between 1 and 10000",
            )? as usize,
            trusted_proxies: var("OLOBASE_TRUSTED_PROXIES")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    crate::proxy::Net::parse(s).ok_or(ConfigError::Invalid {
                        var: "OLOBASE_TRUSTED_PROXIES",
                        message: format!(
                            "`{s}` is not an IP address or CIDR network (e.g. 10.0.0.0/8)"
                        ),
                    })
                })
                .collect::<Result<_, _>>()?,
            cors_origins: var("OLOBASE_CORS_ORIGINS")
                .unwrap_or_default()
                .split(',')
                .map(|o| o.trim().trim_end_matches('/').to_owned())
                .filter(|o| !o.is_empty())
                .map(|o| {
                    if o == "*" {
                        return Ok(o);
                    }
                    origin(&o).ok_or_else(|| ConfigError::Invalid {
                        var: "OLOBASE_CORS_ORIGINS",
                        message: format!("`{o}` is not an origin like https://panel.example.org"),
                    })
                })
                .collect::<Result<_, _>>()?,
            type_property: key_var(
                var("OLOBASE_TYPE_PROPERTY"),
                "OLOBASE_TYPE_PROPERTY",
                "instance_of",
            )?,
            subtype_property: key_var(
                var("OLOBASE_SUBTYPE_PROPERTY"),
                "OLOBASE_SUBTYPE_PROPERTY",
                "subclass_of",
            )?,
            public_url: match var("OLOBASE_PUBLIC_URL")
                .map(|u| u.trim().trim_end_matches('/').to_owned())
            {
                None => None,
                Some(u) if u.starts_with("http://") || u.starts_with("https://") => Some(u),
                Some(_) => {
                    return Err(ConfigError::Invalid {
                        var: "OLOBASE_PUBLIC_URL",
                        message: "expected a URL like https://data.example.org".into(),
                    });
                }
            },
            secret_key: match var("OLOBASE_SECRET_KEY").map(|k| k.trim().to_owned()) {
                None => None,
                Some(k) if k.len() >= 32 => Some(k),
                Some(_) => {
                    return Err(ConfigError::Invalid {
                        var: "OLOBASE_SECRET_KEY",
                        message:
                            "at least 32 characters are required (e.g. `openssl rand -hex 32`)"
                                .into(),
                    });
                }
            },
            create_properties: match var("OLOBASE_CREATE_PROPERTIES").as_deref().map(str::trim) {
                None | Some("true") => true,
                Some("false") => false,
                Some(_) => {
                    return Err(ConfigError::Invalid {
                        var: "OLOBASE_CREATE_PROPERTIES",
                        message: "expected `true` or `false`".into(),
                    });
                }
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::origin;

    #[test]
    fn origin_of_a_panel_address() {
        for (address, expected) in [
            ("https://example.org", Some("https://example.org")),
            ("https://example.org/olobase/", Some("https://example.org")),
            ("https://Example.org:443/a/b", Some("https://example.org")),
            ("http://localhost:8081", Some("http://localhost:8081")),
            ("example.org/olobase", None),
            ("ftp://example.org", None),
        ] {
            assert_eq!(origin(address).as_deref(), expected, "{address}");
        }
    }
}

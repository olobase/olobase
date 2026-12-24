//! Configuration from environment variables.
//!
//! | Variable              | Default                 | Meaning                                         |
//! |-----------------------|-------------------------|-------------------------------------------------|
//! | `DATABASE_URL`        | (required)              | PostgreSQL connection string                    |
//! | `OLOBASE_LISTEN`      | `0.0.0.0:8080`          | HTTP listen address                             |
//! | `OLOBASE_BASE_IRI`    | `http://localhost:8080` | Base of the installation's RDF IRIs             |
//! | `OLOBASE_LANGUAGES`   | (empty = all)           | Accepted content languages, comma-separated     |
//! | `OLOBASE_FALLBACK`    | `en`                    | Default language fallback chain, comma-separated|
//! | `OLOBASE_TOKENS`      | (empty = read-only)     | Static write tokens: `name=token,name2=token2`  |
//! | `OLOBASE_QLEVER_URL`  | (unset = no SPARQL)     | QLever endpoint, e.g. `http://qlever:7019`      |
//! | `OLOBASE_QLEVER_TOKEN`| (unset = no worker)     | QLever access token; enables the sync worker    |
//! | `OLOBASE_SPARQL_TIMEOUT` | `60`                 | `/sparql` timeout in seconds                    |
//! | `OLOBASE_CREATE_PROPERTIES` | `true`            | Create unknown property keys on write           |
//! | `OLOBASE_TYPE_PROPERTY` | `instance_of`         | Key of the property schemas select items by     |
//! | `OLOBASE_CORS_ORIGINS` | (empty = none)         | Browser origins allowed to call the API, comma-separated, or `*` |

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
    /// Origins allowed by CORS (`https://panel.example.org`); `["*"]` for any.
    pub cors_origins: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0} is not set")]
    Missing(&'static str),
    #[error("{var}: {message}")]
    Invalid { var: &'static str, message: String },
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
                Some((name, token)) if !name.trim().is_empty() && token.trim().len() >= 16 => {
                    Ok((name.trim().to_owned(), token.trim().to_owned()))
                }
                _ => Err(ConfigError::Invalid {
                    var: "OLOBASE_TOKENS",
                    message: "expected `name=token` pairs with tokens of at least 16 characters"
                        .into(),
                }),
            })
            .collect::<Result<_, _>>()?;

        Ok(Config {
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
            cors_origins: var("OLOBASE_CORS_ORIGINS")
                .unwrap_or_default()
                .split(',')
                .map(|o| o.trim().trim_end_matches('/').to_owned())
                .filter(|o| !o.is_empty())
                .map(|o| {
                    if o == "*" || o.starts_with("http://") || o.starts_with("https://") {
                        Ok(o)
                    } else {
                        Err(ConfigError::Invalid {
                            var: "OLOBASE_CORS_ORIGINS",
                            message: format!(
                                "`{o}` is not an origin like https://panel.example.org"
                            ),
                        })
                    }
                })
                .collect::<Result<_, _>>()?,
            type_property: match var("OLOBASE_TYPE_PROPERTY") {
                None => "instance_of".into(),
                Some(k) if olobase_core::validate::is_valid_key(k.trim()) => k.trim().to_owned(),
                Some(_) => {
                    return Err(ConfigError::Invalid {
                        var: "OLOBASE_TYPE_PROPERTY",
                        message: "expected a property key, e.g. `instance_of`".into(),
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

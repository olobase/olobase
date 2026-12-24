//! QLever HTTP client: SPARQL query (for `/sparql`) and SPARQL Update (for the
//! sync worker only).
//!
//! QLever serves everything on one URL: `query=` or `update=` as form
//! parameters, `cmd=` for administration. Updates need the access token
//! (`Authorization: Bearer`), which only the sync worker has (rule 1).

use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum QleverError {
    #[error("QLever request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("QLever returned {status}: {body}")]
    Status { status: u16, body: String },
    #[error("no QLever update token configured")]
    NoToken,
}

#[derive(Clone)]
pub struct Qlever {
    http: reqwest::Client,
    url: String,
    token: Option<String>,
}

/// Raw query response, passed through by the `/sparql` proxy.
pub struct QueryResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: axum::body::Bytes,
}

impl Qlever {
    /// `token` is `None` for read-only use (API servers without the worker).
    pub fn new(url: &str, token: Option<String>, query_timeout: Duration) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(query_timeout)
            .build()
            .expect("HTTP client");
        Self {
            http,
            url: url.trim_end_matches('/').to_owned(),
            token,
        }
    }

    /// Runs a read-only query. Never sends the update token.
    pub async fn query(&self, query: &str, accept: &str) -> Result<QueryResponse, QleverError> {
        let res = self
            .http
            .post(&self.url)
            .header(reqwest::header::ACCEPT, accept)
            .form(&[("query", query)])
            .send()
            .await?;
        let status = res.status().as_u16();
        let content_type = res
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = res.bytes().await?;
        Ok(QueryResponse {
            status,
            content_type,
            body,
        })
    }

    /// Sends one SPARQL Update request. QLever applies all operations of a
    /// request atomically: one update thread under a single lock, and queries
    /// see a consistent snapshot (QLever source, `Server.cpp` `processUpdate`).
    pub async fn update(&self, update: &str) -> Result<(), QleverError> {
        let token = self.token.as_deref().ok_or(QleverError::NoToken)?;
        let res = self
            .http
            .post(&self.url)
            .bearer_auth(token)
            .form(&[("update", update)])
            .send()
            .await?;
        if res.status().is_success() {
            return Ok(());
        }
        let status = res.status().as_u16();
        let mut body = res.text().await.unwrap_or_default();
        body.truncate(2000);
        Err(QleverError::Status { status, body })
    }

    /// `true` if QLever answers `cmd=stats`.
    pub async fn ping(&self) -> bool {
        self.http
            .get(&self.url)
            .query(&[("cmd", "stats")])
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
    }
}

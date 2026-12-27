//! Meilisearch as the search engine: [`SearchIndex`] and [`SearchIndexer`]
//! over its REST API (`reqwest`, no SDK).
//!
//! One index holds one [`SearchDoc`] per entity, primary key `id`. Labels
//! and aliases are searched in their normalized form (`labels.norm`,
//! `aliases.norm`), and the query is normalized the same way, so Turkish
//! `I`/`ı` behaves as in PostgreSQL.
//!
//! Meilisearch finds the candidates (word and prefix matches, typo
//! tolerance); the adapter then orders them into the groups every engine
//! shares: an exact label or alias, one that starts with the text, one that
//! contains it, then matches only Meilisearch found (typos). Labels come
//! before aliases, shorter texts first, then Meilisearch's own order. The
//! groups are applied to a window of the first [`WINDOW`] candidates.

use std::time::Duration;

use olobase_core::{EntityId, EntityKind, SearchDoc};
use serde_json::{Value, json};

use crate::error::ApiError;
use crate::search::{
    BoxFuture, Facet, FacetCounts, SearchIndex, SearchIndexer, SearchQuery, SearchResults, Total,
    top,
};

/// Candidates ordered by the adapter per search (and Meilisearch's
/// `maxTotalHits`): pages beyond it are empty.
pub const WINDOW: i64 = 1000;
/// Smallest window, so a short first page still sees exact matches that
/// Meilisearch ranks lower.
const MIN_WINDOW: i64 = 100;
/// Documents per request.
const BATCH: usize = 1000;

#[derive(Clone)]
pub struct Meili {
    http: reqwest::Client,
    url: String,
    key: Option<String>,
    index: String,
    consumer: String,
}

impl Meili {
    pub fn new(url: &str, key: Option<String>, index: &str) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()
            .expect("HTTP client");
        Meili {
            http,
            url: url.trim_end_matches('/').to_owned(),
            key,
            index: index.to_owned(),
            consumer: format!("search:meilisearch:{index}:v{}", crate::search::DOC_VERSION),
        }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let r = self.http.request(method, format!("{}{path}", self.url));
        match &self.key {
            Some(k) => r.bearer_auth(k),
            None => r,
        }
    }

    /// Sends a request; a non-2xx answer becomes an error with
    /// Meilisearch's message.
    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Value, ApiError> {
        let res = req.send().await.map_err(unavailable)?;
        self.send_response(res).await
    }

    async fn send_response(&self, res: reqwest::Response) -> Result<Value, ApiError> {
        let status = res.status();
        let body: Value = res.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Ok(body)
        } else {
            Err(ApiError::Unavailable(format!(
                "Meilisearch answered {status}: {}",
                body["message"].as_str().unwrap_or("no message")
            )))
        }
    }

    /// Waits until an enqueued task is done; fails if the task failed.
    async fn wait(&self, enqueued: Value) -> Result<(), ApiError> {
        let Some(uid) = enqueued["taskUid"].as_u64() else {
            return Ok(());
        };
        let mut delay = Duration::from_millis(10);
        loop {
            let task = self
                .send(self.request(reqwest::Method::GET, &format!("/tasks/{uid}")))
                .await?;
            match task["status"].as_str() {
                Some("succeeded") => return Ok(()),
                Some("failed" | "canceled") => {
                    return Err(ApiError::Unavailable(format!(
                        "Meilisearch task {uid} failed: {}",
                        task["error"]["message"].as_str().unwrap_or("no message")
                    )));
                }
                _ => {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_millis(500));
                }
            }
        }
    }

    /// Creates the index if needed and sets its settings. Idempotent.
    async fn ensure_index(&self) -> Result<(), ApiError> {
        let exists = self
            .request(reqwest::Method::GET, &format!("/indexes/{}", self.index))
            .send()
            .await
            .map_err(unavailable)?
            .status()
            .is_success();
        if !exists {
            let task = self
                .send(
                    self.request(reqwest::Method::POST, "/indexes")
                        .json(&json!({ "uid": self.index, "primaryKey": "id" })),
                )
                .await?;
            self.wait(task).await?;
        }
        let task = self
            .send(
                self.request(reqwest::Method::PATCH, &format!("/indexes/{}/settings", self.index))
                    .json(&json!({
                        "searchableAttributes": ["labels.norm", "aliases.norm", "values.norm"],
                        "typoTolerance": { "disableOnAttributes": ["values.norm"] },
                        "filterableAttributes": ["id", "kind", "types"],
                        "rankingRules": ["words", "exactness", "typo", "attribute", "proximity", "sort"],
                        "pagination": { "maxTotalHits": WINDOW },
                    })),
            )
            .await?;
        self.wait(task).await
    }
}

fn unavailable(e: reqwest::Error) -> ApiError {
    ApiError::Unavailable(format!("Meilisearch is not reachable: {e}"))
}

/// A filter string value: quoted, with `'` and `\` escaped.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn kind_str(kind: EntityKind) -> &'static str {
    match kind {
        EntityKind::Item => "item",
        EntityKind::Property => "property",
        EntityKind::Schema => "schema",
    }
}

fn filter(q: &SearchQuery) -> Vec<String> {
    let mut f = Vec::new();
    if let Some(kind) = q.kind {
        f.push(format!("kind = {}", quote(kind_str(kind))));
    }
    if let Some((_, types)) = &q.types {
        // The type property is fixed per installation; documents hold its values.
        f.push("kind = 'item'".into());
        let list: Vec<String> = types.iter().map(|t| quote(t)).collect();
        f.push(format!("types IN [{}]", list.join(", ")));
    }
    if !q.exclude.is_empty() {
        let list: Vec<String> = q.exclude.iter().map(|id| quote(&id.to_string())).collect();
        f.push(format!("id NOT IN [{}]", list.join(", ")));
    }
    f
}

/// Where Meilisearch matched, from `showMatchesPosition`: field rank and
/// index of the label or alias (a typo match shows its real term).
fn hint(hit: &Value) -> Option<crate::rank::Hint> {
    [("labels.norm", 0u8), ("aliases.norm", 1u8)]
        .into_iter()
        .find_map(|(key, fr)| {
            let pos = hit["_matchesPosition"][key].as_array()?.first()?;
            Some((fr, pos["indices"][0].as_u64().unwrap_or(0) as usize))
        })
}

fn facet_fields(q: &SearchQuery) -> Vec<&'static str> {
    q.facets
        .iter()
        .map(|f| match f {
            Facet::Kind => "kind",
            Facet::Type => "types",
        })
        .collect()
}

/// `facetDistribution` (`{"kind": {"item": 3}}`) as facet counts.
fn facet_counts(q: &SearchQuery, dist: &Value) -> FacetCounts {
    let list = |field: &str| {
        let counts = dist[field]
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_u64().unwrap_or(0)))
                    .collect()
            })
            .unwrap_or_default();
        top(counts)
    };
    FacetCounts {
        kind: q.facets.contains(&Facet::Kind).then(|| list("kind")),
        types: q.facets.contains(&Facet::Type).then(|| list("types")),
    }
}

impl SearchIndex for Meili {
    fn search<'a>(&'a self, q: &'a SearchQuery) -> BoxFuture<'a, Result<SearchResults, ApiError>> {
        Box::pin(async move {
            let text = q.text.trim();
            let (main, queries) = crate::rank::queries(text, &q.langs);
            if text.is_empty() || q.offset + q.limit > WINDOW {
                return Ok(SearchResults {
                    hits: Vec::new(),
                    total: None,
                    facets: Default::default(),
                });
            }
            let window = (q.offset + q.limit).max(MIN_WINDOW);
            let res = self
                .send(
                    self.request(
                        reqwest::Method::POST,
                        &format!("/indexes/{}/search", self.index),
                    )
                    .json(&json!({
                        "q": main,
                        "limit": window,
                        "offset": 0,
                        "filter": filter(q),
                        "attributesToRetrieve": ["id", "kind", "types", "labels", "aliases", "values"],
                        "showMatchesPosition": true,
                        "facets": facet_fields(q),
                    })),
                )
                .await?;
            let searchable = crate::rank::searchable(text);
            let found = res["hits"].as_array().cloned().unwrap_or_default();
            let candidates = found.iter().filter_map(|h| {
                let id = h["id"].as_str()?.parse::<EntityId>().ok()?;
                Some((id, h, hint(h)))
            });
            let hits =
                crate::rank::order(candidates, &queries, None, searchable, q.offset, q.limit);
            let (total, facets) = if searchable {
                let total = res["estimatedTotalHits"].as_u64().map(|value| Total {
                    value,
                    exact: false,
                });
                (total, facet_counts(q, &res["facetDistribution"]))
            } else {
                // Meilisearch matched everything: count the real matches
                // among the candidates instead.
                let real: Vec<&Value> = found
                    .iter()
                    .filter(|h| {
                        crate::rank::best_match(h, &queries, None, None)
                            .is_some_and(|m| m.0 < crate::rank::TYPO)
                    })
                    .collect();
                let total = Total {
                    value: real.len() as u64,
                    exact: (found.len() as i64) < window,
                };
                (Some(total), crate::rank::local_facets(q, &real))
            };
            Ok(SearchResults {
                hits,
                total,
                facets,
            })
        })
    }
}

impl SearchIndexer for Meili {
    fn consumer(&self) -> &str {
        &self.consumer
    }

    fn prepare(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(self.ensure_index())
    }

    fn upsert<'a>(&'a self, docs: &'a [SearchDoc]) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            for chunk in docs.chunks(BATCH) {
                // POST replaces whole documents (PUT would merge fields).
                let task = self
                    .send(
                        self.request(
                            reqwest::Method::POST,
                            &format!("/indexes/{}/documents", self.index),
                        )
                        .json(chunk),
                    )
                    .await?;
                self.wait(task).await?;
            }
            Ok(())
        })
    }

    fn delete<'a>(&'a self, ids: &'a [EntityId]) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            for chunk in ids.chunks(BATCH) {
                let ids: Vec<String> = chunk.iter().map(|id| id.to_string()).collect();
                let task = self
                    .send(
                        self.request(
                            reqwest::Method::POST,
                            &format!("/indexes/{}/documents/delete-batch", self.index),
                        )
                        .json(&ids),
                    )
                    .await?;
                self.wait(task).await?;
            }
            Ok(())
        })
    }

    fn drop_index(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            let res = self
                .request(reqwest::Method::DELETE, &format!("/indexes/{}", self.index))
                .send()
                .await
                .map_err(unavailable)?;
            if res.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(());
            }
            let status = res.status();
            let body: Value = res.json().await.unwrap_or(Value::Null);
            if !status.is_success() {
                return Err(ApiError::Unavailable(format!(
                    "Meilisearch answered {status}: {}",
                    body["message"].as_str().unwrap_or("no message")
                )));
            }
            self.wait(body).await
        })
    }

    fn count(&self) -> BoxFuture<'_, Result<Option<u64>, ApiError>> {
        Box::pin(async move {
            let res = self
                .request(
                    reqwest::Method::GET,
                    &format!("/indexes/{}/stats", self.index),
                )
                .send()
                .await
                .map_err(unavailable)?;
            if res.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            let body = self.send_response(res).await?;
            Ok(body["numberOfDocuments"].as_u64())
        })
    }

    fn describe(&self) -> String {
        format!("meilisearch index {} at {}", self.index, self.url)
    }

    fn reset(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            self.ensure_index().await?;
            let task = self
                .send(self.request(
                    reqwest::Method::DELETE,
                    &format!("/indexes/{}/documents", self.index),
                ))
                .await?;
            self.wait(task).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_and_hints() {
        assert_eq!(quote("it's"), "'it\\'s'");
        let hit = json!({ "_matchesPosition": { "aliases.norm": [{ "start": 0, "length": 3, "indices": [2] }] } });
        assert_eq!(hint(&hit), Some((1, 2)));
        assert_eq!(hint(&json!({})), None);
    }
}

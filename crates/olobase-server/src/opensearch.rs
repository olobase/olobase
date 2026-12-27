//! OpenSearch as the search engine: [`SearchIndex`] and [`SearchIndexer`]
//! over its REST API (`reqwest`, no SDK).
//!
//! One index holds one [`SearchDoc`] per entity (document id = entity id).
//! The normalized labels and aliases (`labels.norm`, `aliases.norm`) are
//! `keyword` fields, so equal, starts-with and contains are exact `term`,
//! `prefix` and `wildcard` queries, as in PostgreSQL (matches inside words
//! included). A `words` subfield (standard analyzer) adds typo matches with
//! `fuzziness: AUTO`. The query is normalized in core like the documents.
//!
//! The candidates are ordered into the shared groups by [`crate::rank`],
//! over a window of the first [`WINDOW`].

use std::time::Duration;

use olobase_core::{EntityId, EntityKind, SearchDoc};
use serde_json::{Value, json};

use crate::error::ApiError;
use crate::search::{
    BoxFuture, DOC_VERSION, FACET_SIZE, Facet, FacetCounts, SearchIndex, SearchIndexer,
    SearchQuery, SearchResults, Total, top,
};

/// Candidates ordered per search; pages beyond it are empty.
pub const WINDOW: i64 = 1000;
/// Smallest window, so a short first page still sees the best matches.
const MIN_WINDOW: i64 = 100;
/// Documents per bulk request.
const BATCH: usize = 1000;

#[derive(Clone)]
pub struct OpenSearch {
    http: reqwest::Client,
    url: String,
    /// Basic authentication: `user:password`.
    auth: Option<(String, String)>,
    index: String,
    consumer: String,
}

impl OpenSearch {
    /// `key` is `user:password` for basic authentication, if any.
    pub fn new(url: &str, key: Option<&str>, index: &str) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()
            .expect("HTTP client");
        OpenSearch {
            http,
            url: url.trim_end_matches('/').to_owned(),
            auth: key.and_then(|k| k.split_once(':').map(|(u, p)| (u.to_owned(), p.to_owned()))),
            index: index.to_owned(),
            consumer: format!("search:opensearch:{index}:v{}", crate::search::DOC_VERSION),
        }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let r = self.http.request(method, format!("{}{path}", self.url));
        match &self.auth {
            Some((u, p)) => r.basic_auth(u, Some(p)),
            None => r,
        }
    }

    /// Sends a request; a non-2xx answer becomes an error with OpenSearch's
    /// reason.
    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Value, ApiError> {
        let res = req.send().await.map_err(unavailable)?;
        let status = res.status();
        let body: Value = res.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Ok(body)
        } else {
            Err(ApiError::Unavailable(format!(
                "OpenSearch answered {status}: {}",
                reason(&body)
            )))
        }
    }

    async fn exists(&self) -> Result<bool, ApiError> {
        let res = self
            .request(reqwest::Method::HEAD, &format!("/{}", self.index))
            .send()
            .await
            .map_err(unavailable)?;
        Ok(res.status().is_success())
    }

    /// Creates the index with its mapping if it does not exist; recreates
    /// it (empty) if its mapping is for an older document shape.
    async fn ensure_index(&self) -> Result<(), ApiError> {
        if self.exists().await? {
            let m = self
                .send(self.request(reqwest::Method::GET, &format!("/{}/_mapping", self.index)))
                .await?;
            let version = m[&self.index]["mappings"]["_meta"]["olobase_doc"].as_u64();
            if version == Some(u64::from(DOC_VERSION)) {
                return Ok(());
            }
            tracing::info!(index = %self.index, "search index has an older mapping; recreating it");
            self.send(self.request(reqwest::Method::DELETE, &format!("/{}", self.index)))
                .await?;
        }
        let term = json!({
            "properties": {
                "lang": { "type": "keyword" },
                "text": { "type": "keyword", "index": false },
                "norm": {
                    "type": "keyword",
                    "fields": { "words": { "type": "text", "analyzer": "standard" } }
                }
            }
        });
        let res = self
            .request(reqwest::Method::PUT, &format!("/{}", self.index))
            .json(&json!({
                "mappings": {
                    "_meta": { "olobase_doc": DOC_VERSION },
                    "dynamic": false,
                    "properties": {
                        "id": { "type": "keyword" },
                        "kind": { "type": "keyword" },
                        "key": { "type": "keyword" },
                        "types": { "type": "keyword" },
                        "values": {
                            "properties": {
                                "property": { "type": "keyword" },
                                "lang": { "type": "keyword" },
                                "text": { "type": "keyword", "index": false },
                                "norm": { "type": "keyword" }
                            }
                        },
                        "labels": term,
                        "aliases": term,
                    }
                }
            }))
            .send()
            .await
            .map_err(unavailable)?;
        let status = res.status();
        let body: Value = res.json().await.unwrap_or(Value::Null);
        // Another replica may have created it in the meantime.
        if status.is_success() || body["error"]["type"] == "resource_already_exists_exception" {
            Ok(())
        } else {
            Err(ApiError::Unavailable(format!(
                "OpenSearch could not create the index: {}",
                reason(&body)
            )))
        }
    }

    /// Sends NDJSON bulk lines; with `wait`, until they are searchable.
    async fn bulk(&self, lines: &[Value], wait: bool) -> Result<(), ApiError> {
        if lines.is_empty() {
            return Ok(());
        }
        let path = if wait {
            "/_bulk?refresh=wait_for"
        } else {
            "/_bulk"
        };
        let mut body = String::new();
        for l in lines {
            body.push_str(&l.to_string());
            body.push('\n');
        }
        let res = self
            .send(
                self.request(reqwest::Method::POST, path)
                    .header(reqwest::header::CONTENT_TYPE, "application/x-ndjson")
                    .body(body),
            )
            .await?;
        if res["errors"] == true {
            let failed = res["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|i| i.as_object()?.values().next())
                // Deleting a document that is not there is fine.
                .find(|r| r["error"].is_object() && r["status"] != 404);
            if let Some(r) = failed {
                return Err(ApiError::Unavailable(format!(
                    "OpenSearch rejected document {}: {}",
                    r["_id"].as_str().unwrap_or("?"),
                    r["error"]["reason"].as_str().unwrap_or("no reason")
                )));
            }
        }
        Ok(())
    }
}

fn unavailable(e: reqwest::Error) -> ApiError {
    ApiError::Unavailable(format!("OpenSearch is not reachable: {e}"))
}

fn reason(body: &Value) -> String {
    body["error"]["reason"]
        .as_str()
        .or(body["error"].as_str())
        .unwrap_or("no reason")
        .to_owned()
}

fn kind_str(kind: EntityKind) -> &'static str {
    match kind {
        EntityKind::Item => "item",
        EntityKind::Property => "property",
        EntityKind::Schema => "schema",
    }
}

/// Escapes `*`, `?` and `\` for a `wildcard` query.
fn wildcard_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '*' | '?' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The query body: filters, and one clause per field and query text for
/// each way of matching (boosts put the groups roughly in order; the exact
/// order comes from [`crate::rank`]).
fn query(q: &SearchQuery, queries: &[String], searchable: bool, size: i64) -> Value {
    let mut filter = Vec::new();
    if let Some(kind) = q.kind {
        filter.push(json!({ "term": { "kind": kind_str(kind) } }));
    }
    if let Some((_, types)) = &q.types {
        filter.push(json!({ "term": { "kind": "item" } }));
        filter.push(json!({ "terms": { "types": types } }));
    }
    let mut should = Vec::new();
    for field in ["labels.norm", "aliases.norm", "values.norm"] {
        for t in queries {
            should.push(json!({ "term": { field: { "value": t, "boost": 100 } } }));
            should.push(json!({ "prefix": { field: { "value": t, "boost": 10 } } }));
            should.push(json!({ "wildcard": { field: {
                "value": format!("*{}*", wildcard_escape(t)), "boost": 1 } } }));
            if searchable && field != "values.norm" {
                should.push(json!({ "match": { format!("{field}.words"): {
                    "query": t, "fuzziness": "AUTO", "operator": "and", "boost": 0.5 } } }));
            }
        }
    }
    let exclude: Vec<String> = q.exclude.iter().map(|id| id.to_string()).collect();
    let mut aggs = serde_json::Map::new();
    for f in &q.facets {
        let (name, field) = match f {
            Facet::Kind => ("kind", "kind"),
            Facet::Type => ("types", "types"),
        };
        aggs.insert(
            name.into(),
            json!({ "terms": { "field": field, "size": FACET_SIZE } }),
        );
    }
    json!({
        "aggs": aggs,
        "size": size,
        "_source": ["id", "labels", "aliases", "values"],
        "track_total_hits": true,
        "query": { "bool": {
            "filter": filter,
            "must_not": [{ "ids": { "values": exclude } }],
            "should": should,
            "minimum_should_match": 1
        } }
    })
}

/// `terms` aggregations (`{"kind": {"buckets": [...]}}`) as facet counts.
fn facet_counts(q: &SearchQuery, aggs: &Value) -> FacetCounts {
    let list = |name: &str| {
        let counts = aggs[name]["buckets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| Some((b["key"].as_str()?.to_owned(), b["doc_count"].as_u64()?)))
            .collect();
        top(counts)
    };
    FacetCounts {
        kind: q.facets.contains(&Facet::Kind).then(|| list("kind")),
        types: q.facets.contains(&Facet::Type).then(|| list("types")),
    }
}

impl SearchIndex for OpenSearch {
    fn search<'a>(&'a self, q: &'a SearchQuery) -> BoxFuture<'a, Result<SearchResults, ApiError>> {
        Box::pin(async move {
            let text = q.text.trim();
            let (_, queries) = crate::rank::queries(text, &q.langs);
            if text.is_empty() || q.offset + q.limit > WINDOW {
                return Ok(SearchResults {
                    hits: Vec::new(),
                    total: None,
                    facets: Default::default(),
                });
            }
            let searchable = crate::rank::searchable(text);
            let size = (q.offset + q.limit).max(MIN_WINDOW);
            let res = self
                .send(
                    self.request(reqwest::Method::POST, &format!("/{}/_search", self.index))
                        .json(&query(q, &queries, searchable, size)),
                )
                .await?;
            let total = res["hits"]["total"]["value"].as_u64().map(|value| Total {
                value,
                exact: res["hits"]["total"]["relation"] == "eq",
            });
            let facets = facet_counts(q, &res["aggregations"]);
            let hits = res["hits"]["hits"].as_array().cloned().unwrap_or_default();
            let candidates = hits.iter().filter_map(|h| {
                let id = h["_id"].as_str()?.parse::<EntityId>().ok()?;
                Some((id, &h["_source"]))
            });
            let hits =
                crate::rank::order(candidates, &queries, None, searchable, q.offset, q.limit);
            Ok(SearchResults {
                hits,
                total,
                facets,
            })
        })
    }
}

impl SearchIndexer for OpenSearch {
    fn consumer(&self) -> &str {
        &self.consumer
    }

    fn prepare(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(self.ensure_index())
    }

    fn upsert<'a>(&'a self, docs: &'a [SearchDoc]) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            for chunk in docs.chunks(BATCH) {
                let mut lines = Vec::with_capacity(chunk.len() * 2);
                for d in chunk {
                    lines.push(
                        json!({ "index": { "_index": self.index, "_id": d.id.to_string() } }),
                    );
                    lines.push(serde_json::to_value(d).map_err(|e| {
                        ApiError::Unavailable(format!("cannot serialize {}: {e}", d.id))
                    })?);
                }
                // Waiting takes up to a second. A full batch comes from a worker
                // with a lot to catch up on: only its last, smaller one waits.
                self.bulk(&lines, chunk.len() < BATCH).await?;
            }
            Ok(())
        })
    }

    fn delete<'a>(&'a self, ids: &'a [EntityId]) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            for chunk in ids.chunks(BATCH) {
                let lines: Vec<Value> = chunk
                    .iter()
                    .map(|id| json!({ "delete": { "_index": self.index, "_id": id.to_string() } }))
                    .collect();
                self.bulk(&lines, true).await?;
            }
            Ok(())
        })
    }

    fn drop_index(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            if self.exists().await? {
                self.send(self.request(reqwest::Method::DELETE, &format!("/{}", self.index)))
                    .await?;
            }
            Ok(())
        })
    }

    fn count(&self) -> BoxFuture<'_, Result<Option<u64>, ApiError>> {
        Box::pin(async move {
            if !self.exists().await? {
                return Ok(None);
            }
            // What was written without waiting counts too.
            let refresh = format!("/{}/_refresh", self.index);
            self.send(self.request(reqwest::Method::POST, &refresh))
                .await?;
            let body = self
                .send(self.request(reqwest::Method::GET, &format!("/{}/_count", self.index)))
                .await?;
            Ok(body["count"].as_u64())
        })
    }

    fn describe(&self) -> String {
        format!("opensearch index {} at {}", self.index, self.url)
    }

    fn reset(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            if self.exists().await? {
                self.send(self.request(reqwest::Method::DELETE, &format!("/{}", self.index)))
                    .await?;
            }
            self.ensure_index().await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_shape() {
        assert_eq!(wildcard_escape("a*b?c\\"), "a\\*b\\?c\\\\");
        let q = SearchQuery {
            text: "ada".into(),
            kind: Some(EntityKind::Item),
            langs: vec![],
            limit: 10,
            offset: 0,
            types: Some(("P1".into(), vec!["E5".into()])),
            exclude: vec!["E2".parse().unwrap()],
            type_property: Some("P1".into()),
            facets: vec![Facet::Kind],
        };
        let body = query(&q, &["ada".into()], true, 100);
        let b = &body["query"]["bool"];
        assert_eq!(b["filter"].as_array().unwrap().len(), 3);
        assert_eq!(b["must_not"][0]["ids"]["values"], json!(["E2"]));
        // term, prefix, wildcard and fuzzy match for labels and aliases;
        // values without the fuzzy match.
        assert_eq!(b["should"].as_array().unwrap().len(), 11);
        let body = query(&q, &["%".into()], false, 100);
        assert_eq!(body["query"]["bool"]["should"].as_array().unwrap().len(), 9);
    }
}

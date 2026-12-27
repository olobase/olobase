//! QLever as the search engine (experimental): [`SearchIndex`] and
//! [`SearchIndexer`] over SPARQL. Meant for a QLever instance of its own,
//! because the search triples would be visible in `/sparql`.
//!
//! Every entity becomes a few triples, with IRIs that carry the index name
//! so that several indexes fit in one instance:
//!
//! | Predicate | Object |
//! |---|---|
//! | `doc` | the [`SearchDoc`] as JSON, for [`crate::rank`] |
//! | `kind`, `type` | for filters and facets |
//! | `term`, `value` | whole labels / aliases and statement values |
//! | `word`, `vword` | their words |
//! | `spelled` | `word`, a space and the word with its accents, for completion |
//! | `length` | of the shortest label or alias, to order candidates |
//!
//! Terms and words are normalized in core and without accents
//! (`core::lang::fold_accents`), so `guvenc` finds `Güvenç`; the ranking
//! puts the exact spelling first. Every word of the query must occur, the
//! last one may be the start of a word. No matches inside words, no typos.
//!
//! Prefixes are `STRSTARTS`, not `REGEX(?w, "^…")`: with the QLever version
//! this was written for, the latter is wrong for triples added by updates.
//! Not `STRSTARTS(STR(?w), …)` either: that reads every word instead of
//! the matching range of the sorted vocabulary (seconds, not milliseconds).

use std::collections::BTreeSet;
use std::time::Duration;

use futures_util::future::{join_all, try_join, try_join_all};
use olobase_core::lang::fold_accents;
use olobase_core::{EntityId, EntityKind, SearchDoc};
use serde_json::Value;

use crate::error::ApiError;
use crate::qlever::{Qlever, QleverError};
use crate::search::{
    BoxFuture, Completion, DOC_VERSION, FACET_SIZE, Facet, FacetCounts, SearchIndex, SearchIndexer,
    SearchQuery, SearchResults, Total, top,
};

/// Candidates ordered per search; pages beyond it are empty.
pub const WINDOW: i64 = 1000;
/// Smallest window, so a short first page still sees the best matches.
const MIN_WINDOW: i64 = 100;
/// Entities per update request.
const BATCH: usize = 1000;
/// Version of the triples made from a document. A change makes the server
/// build the index again, like a new [`DOC_VERSION`].
const LAYOUT: u32 = 1;
/// Completions read from QLever, before those spelled as typed move up.
const COMPLETIONS: usize = 100;
/// Longest word indexed (characters).
const MAX_WORD: usize = 100;
const PREDICATES: [&str; 9] = [
    "doc", "kind", "type", "term", "value", "word", "vword", "spelled", "length",
];

#[derive(Clone)]
pub struct QleverSearch {
    /// Without the token: queries never send it.
    query: Qlever,
    update: Qlever,
    url: String,
    index: String,
    consumer: String,
}

impl QleverSearch {
    /// `key` is QLever's access token.
    pub fn new(url: &str, key: &str, index: &str) -> Self {
        QleverSearch {
            query: Qlever::new(url, None, Duration::from_secs(30)),
            update: Qlever::new(url, Some(key.to_owned()), Duration::from_secs(120)),
            url: url.trim_end_matches('/').to_owned(),
            index: index.to_owned(),
            consumer: format!("search:qlever:{index}:v{}", version()),
        }
    }

    /// Index names are `[a-z0-9_-]` (checked by the configuration), so
    /// nothing needs escaping.
    fn iri(&self, name: &str) -> String {
        format!("<urn:olobase-search:{}:{name}>", self.index)
    }

    /// Runs a `SELECT`; one vector of strings per row (unbound: empty).
    async fn select(&self, query: &str) -> Result<Vec<Vec<String>>, ApiError> {
        let res = self
            .query
            .query(query, "application/sparql-results+json")
            .await
            .map_err(failed)?;
        let bytes = axum::body::to_bytes(res.body, usize::MAX)
            .await
            .map_err(|e| ApiError::Unavailable(format!("QLever search failed: {e}")))?;
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let (Some(vars), Some(rows)) = (
            body["head"]["vars"].as_array(),
            body["results"]["bindings"].as_array(),
        ) else {
            return Err(ApiError::Unavailable(format!(
                "QLever search answered {}: {}",
                res.status,
                body["exception"].as_str().unwrap_or("no message")
            )));
        };
        Ok(rows
            .iter()
            .map(|r| {
                vars.iter()
                    .filter_map(Value::as_str)
                    .map(|v| r[v]["value"].as_str().unwrap_or_default().to_owned())
                    .collect()
            })
            .collect())
    }

    async fn run_update(&self, update: &str) -> Result<(), ApiError> {
        self.update.update(update).await.map_err(failed)
    }

    /// The [`version`] the index was made for; `None`: no index.
    async fn version(&self) -> Result<Option<String>, ApiError> {
        let rows = self
            .select(&format!(
                "SELECT ?v {{ {} {} ?v }}",
                self.iri("index"),
                self.iri("version")
            ))
            .await?;
        Ok(rows.into_iter().next().map(|mut r| r.swap_remove(0)))
    }

    async fn remove_all(&self) -> Result<(), ApiError> {
        // One operation per predicate keeps each one small.
        let ops: Vec<String> = PREDICATES
            .iter()
            .chain(&["version"])
            .map(|p| format!("DELETE WHERE {{ ?s {} ?o }}", self.iri(p)))
            .collect();
        self.run_update(&ops.join(" ;\n")).await
    }

    /// Says that the index exists, and which version it is.
    fn version_triple(&self) -> String {
        format!(
            "{} {} \"{}\" .\n",
            self.iri("index"),
            self.iri("version"),
            version()
        )
    }

    async fn create(&self) -> Result<(), ApiError> {
        self.run_update(&format!("INSERT DATA {{ {} }}", self.version_triple()))
            .await
    }

    /// Deletes every triple of the entities.
    fn delete_op(&self, ids: &[EntityId]) -> String {
        let subjects: Vec<String> = ids.iter().map(|id| self.iri(&id.to_string())).collect();
        format!(
            "DELETE {{ ?s ?p ?o }} WHERE {{ VALUES ?s {{ {} }} ?s ?p ?o }}",
            subjects.join(" ")
        )
    }

    /// The triples of a document.
    fn triples(&self, d: &SearchDoc) -> Result<String, ApiError> {
        let json = serde_json::to_string(d)
            .map_err(|e| ApiError::Unavailable(format!("cannot serialize {}: {e}", d.id)))?;
        let mut parts = vec![
            format!("{} {}", self.iri("doc"), literal(&json)),
            format!("{} \"{}\"", self.iri("kind"), kind_str(d.kind)),
        ];
        for t in &d.types {
            parts.push(format!("{} \"{t}\"", self.iri("type")));
        }
        let terms: BTreeSet<String> = d
            .labels
            .iter()
            .chain(&d.aliases)
            .map(|t| fold_accents(&t.norm))
            .collect();
        let values: BTreeSet<String> = d.values.iter().map(|v| fold_accents(&v.norm)).collect();
        for (texts, whole, word) in [(&terms, "term", "word"), (&values, "value", "vword")] {
            for t in texts {
                parts.push(format!("{} {}", self.iri(whole), literal(t)));
            }
            let all: BTreeSet<String> = texts.iter().flat_map(|t| words(t)).collect();
            for w in all {
                parts.push(format!("{} {}", self.iri(word), literal(&w)));
            }
        }
        let spelled: BTreeSet<String> = d
            .labels
            .iter()
            .chain(&d.aliases)
            .flat_map(|t| words(&t.norm))
            .map(|w| format!("{} {w}", fold_accents(&w)))
            .collect();
        for s in spelled {
            parts.push(format!("{} {}", self.iri("spelled"), literal(&s)));
        }
        let length = terms.iter().map(|t| t.chars().count()).min().unwrap_or(0);
        parts.push(format!("{} {length}", self.iri("length")));
        Ok(format!(
            "{} {} .\n",
            self.iri(&d.id.to_string()),
            parts.join(" ; ")
        ))
    }

    /// Patterns binding `?e` to the entities that have every word of one of
    /// the queries, in labels and aliases (`word`) or values (`vword`).
    fn word_pattern(&self, predicate: &str, queries: &[Vec<String>]) -> String {
        let p = self.iri(predicate);
        let union: Vec<String> = queries
            .iter()
            .map(|words| {
                let last = words.len() - 1;
                let mut s = String::from("{ ");
                for w in &words[..last] {
                    s.push_str(&format!("?e {p} {} . ", literal(w)));
                }
                s.push_str(&format!(
                    "?e {p} ?w . FILTER(STRSTARTS(?w, {})) }}",
                    literal(&words[last])
                ));
                s
            })
            .collect();
        union.join(" UNION ")
    }

    /// The query's filters on `?e`.
    fn filters(&self, q: &SearchQuery) -> String {
        let mut s = String::new();
        match (&q.types, q.kind) {
            (Some(_), Some(kind)) if kind != EntityKind::Item => s.push_str(" FILTER(false)"),
            (Some((_, types)), _) => {
                let list: Vec<String> = types.iter().map(|t| literal(t)).collect();
                s.push_str(&format!(
                    " {{ SELECT DISTINCT ?e {{ VALUES ?y {{ {} }} ?e {} ?y }} }}",
                    list.join(" "),
                    self.iri("type")
                ));
            }
            (None, Some(kind)) => {
                s.push_str(&format!(
                    " ?e {} \"{}\" .",
                    self.iri("kind"),
                    kind_str(kind)
                ));
            }
            (None, None) => {}
        }
        if !q.exclude.is_empty() {
            let ids: Vec<String> = q.exclude.iter().map(|i| self.iri(&i.to_string())).collect();
            s.push_str(&format!(" FILTER(?e NOT IN ({}))", ids.join(", ")));
        }
        s
    }

    /// Entity IDs of the best candidates, roughly in the final order: whole
    /// terms, starts of terms, words; labels and aliases before values.
    async fn candidates(
        &self,
        folded: &[String],
        words: &[Vec<String>],
        filters: &str,
        size: i64,
    ) -> Result<Vec<EntityId>, ApiError> {
        let equal: Vec<String> = folded.iter().map(|t| literal(t)).collect();
        let equal = |p: &str| {
            format!(
                "VALUES ?t {{ {} }} ?e {} ?t .",
                equal.join(" "),
                self.iri(p)
            )
        };
        let term = self.iri("term");
        let starts: Vec<String> = folded
            .iter()
            .map(|t| format!("{{ ?e {term} ?t . FILTER(STRSTARTS(?t, {})) }}", literal(t)))
            .collect();
        let starts = starts.join(" UNION ");
        let patterns = [
            equal("term"),
            starts,
            self.word_pattern("word", words),
            equal("value"),
            self.word_pattern("vword", words),
        ];
        let length = self.iri("length");
        let queries: Vec<String> = patterns
            .iter()
            .map(|p| {
                format!(
                    "SELECT ?e ?n {{ {{ SELECT DISTINCT ?e {{ {p} }} }} ?e {length} ?n .{filters} }} \
                     ORDER BY ?n ?e LIMIT {size}"
                )
            })
            .collect();
        let lists = try_join_all(queries.iter().map(|q| self.select(q))).await?;
        let mut seen = BTreeSet::new();
        Ok(lists
            .iter()
            .flatten()
            .filter_map(|r| r[0].rsplit(':').next()?.parse().ok())
            .filter(|id| seen.insert(*id))
            .collect())
    }

    async fn documents(&self, ids: &[EntityId]) -> Result<Vec<(EntityId, Value)>, ApiError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let list: Vec<String> = ids.iter().map(|i| self.iri(&i.to_string())).collect();
        let rows = self
            .select(&format!(
                "SELECT ?e ?d {{ VALUES ?e {{ {} }} ?e {} ?d }}",
                list.join(" "),
                self.iri("doc")
            ))
            .await?;
        let mut docs: std::collections::HashMap<EntityId, Value> = rows
            .iter()
            .filter_map(|r| {
                let id = r[0].rsplit(':').next()?.parse().ok()?;
                Some((id, serde_json::from_str(&r[1]).ok()?))
            })
            .collect();
        // Back in the candidates' order.
        Ok(ids
            .iter()
            .filter_map(|id| Some((*id, docs.remove(id)?)))
            .collect())
    }

    /// The number of matches and the facets the query asks for.
    async fn counts(
        &self,
        q: &SearchQuery,
        words: &[Vec<String>],
        filters: &str,
    ) -> Result<(u64, FacetCounts), ApiError> {
        let matches = format!(
            "{{ SELECT DISTINCT ?e {{ {} UNION {} }} }}{filters}",
            self.word_pattern("word", words),
            self.word_pattern("vword", words)
        );
        let total = format!("SELECT (COUNT(?e) AS ?n) {{ {matches} }}");
        let mut queries = vec![total];
        for f in &q.facets {
            let p = self.iri(match f {
                Facet::Kind => "kind",
                Facet::Type => "type",
            });
            queries.push(format!(
                "SELECT ?v (COUNT(?e) AS ?n) {{ {matches} ?e {p} ?v }} \
                 GROUP BY ?v ORDER BY DESC(?n) ?v LIMIT {FACET_SIZE}"
            ));
        }
        let mut results = join_all(queries.iter().map(|q| self.select(q)))
            .await
            .into_iter();
        let total = results.next().expect("the total query")?;
        let total = total.first().and_then(|r| r[0].parse().ok()).unwrap_or(0);
        let mut facets = FacetCounts::default();
        for (f, rows) in q.facets.iter().zip(results) {
            let list = top(rows?
                .into_iter()
                .filter_map(|r| Some((r[0].clone(), r[1].parse().ok()?)))
                .collect());
            match f {
                Facet::Kind => facets.kind = Some(list),
                Facet::Type => facets.types = Some(list),
            }
        }
        Ok((total, facets))
    }
}

/// What an index must have been made with.
fn version() -> String {
    format!("{DOC_VERSION}.{LAYOUT}")
}

fn failed(e: QleverError) -> ApiError {
    ApiError::Unavailable(format!("QLever search failed: {e}"))
}

fn kind_str(kind: EntityKind) -> &'static str {
    match kind {
        EntityKind::Item => "item",
        EntityKind::Property => "property",
        EntityKind::Schema => "schema",
    }
}

/// A SPARQL string literal.
fn literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The words of a folded text: runs of letters, digits and the marks that
/// belong to them.
fn words(text: &str) -> Vec<String> {
    use olobase_core::lang::is_word_char;
    text.split(|c| !is_word_char(c))
        .filter(|w| !w.is_empty())
        .map(|w| w.chars().take(MAX_WORD).collect())
        .collect()
}

impl SearchIndex for QleverSearch {
    fn search<'a>(&'a self, q: &'a SearchQuery) -> BoxFuture<'a, Result<SearchResults, ApiError>> {
        Box::pin(async move {
            let text = q.text.trim();
            let (_, queries) = crate::rank::queries(text, &q.langs);
            let mut folded: Vec<String> = queries.iter().map(|t| fold_accents(t)).collect();
            folded.sort();
            folded.dedup();
            let words: Vec<Vec<String>> = folded
                .iter()
                .map(|t| words(t))
                .filter(|w| !w.is_empty())
                .collect();
            if words.is_empty() {
                // Only punctuation: nothing to look up.
                return Ok(SearchResults {
                    hits: Vec::new(),
                    total: Some(Total {
                        value: 0,
                        exact: true,
                    }),
                    facets: FacetCounts {
                        kind: q.facets.contains(&Facet::Kind).then(Vec::new),
                        types: q.facets.contains(&Facet::Type).then(Vec::new),
                    },
                });
            }
            if q.offset + q.limit > WINDOW {
                return Ok(SearchResults {
                    hits: Vec::new(),
                    total: None,
                    facets: Default::default(),
                });
            }
            let filters = self.filters(q);
            let size = (q.offset + q.limit).max(MIN_WINDOW);
            let hits = async {
                let ids = self.candidates(&folded, &words, &filters, size).await?;
                self.documents(&ids).await
            };
            let (docs, (total, facets)) = try_join(hits, self.counts(q, &words, &filters)).await?;
            let hits = crate::rank::order(
                docs.iter().map(|(id, d)| (*id, d)),
                &queries,
                Some(&folded),
                true,
                q.offset,
                q.limit,
            );
            Ok(SearchResults {
                hits,
                total: Some(Total {
                    value: total,
                    exact: true,
                }),
                facets,
            })
        })
    }

    fn complete<'a>(
        &'a self,
        q: &'a SearchQuery,
    ) -> BoxFuture<'a, Result<Vec<Completion>, ApiError>> {
        Box::pin(async move {
            // After a space or a sign there is no unfinished word.
            if !q.text.ends_with(olobase_core::lang::is_word_char) {
                return Ok(Vec::new());
            }
            let (_, queries) = crate::rank::queries(&q.text, &q.langs);
            let typed: Vec<Vec<String>> = queries.iter().map(|t| words(t)).collect();
            let folded: BTreeSet<Vec<String>> = queries
                .iter()
                .map(|t| words(&fold_accents(t)))
                .filter(|w| !w.is_empty())
                .collect();
            if folded.is_empty() {
                return Ok(Vec::new());
            }
            let (word, spelled) = (self.iri("word"), self.iri("spelled"));
            let patterns: Vec<String> = folded
                .iter()
                .map(|words| {
                    let (last, before) = words.split_last().expect("not empty");
                    let before: String = before
                        .iter()
                        .map(|w| format!("?e {word} {} . ", literal(w)))
                        .collect();
                    format!(
                        "{{ {before}?e {spelled} ?s . FILTER(STRSTARTS(?s, {})) }}",
                        literal(last)
                    )
                })
                .collect();
            let rows = self
                .select(&format!(
                    "SELECT ?s (COUNT(?e) AS ?n) {{ {}{} }} \
                     GROUP BY ?s ORDER BY DESC(?n) ?s LIMIT {COMPLETIONS}",
                    patterns.join(" UNION "),
                    self.filters(q)
                ))
                .await?;
            let mut list: Vec<Completion> = rows
                .iter()
                .filter_map(|r| {
                    Some(Completion {
                        word: r[0].split_once(' ')?.1.to_owned(),
                        count: r[1].parse().ok()?,
                    })
                })
                // Not a word that is already there.
                .filter(|c| !typed.iter().any(|t| t.contains(&c.word)))
                .collect();
            // Stable: otherwise the most used first.
            list.sort_by_key(|c| {
                !typed
                    .iter()
                    .filter_map(|t| t.last())
                    .any(|t| c.word.starts_with(t.as_str()))
            });
            list.truncate(usize::try_from(q.limit).unwrap_or(0));
            Ok(list)
        })
    }
}

impl SearchIndexer for QleverSearch {
    fn consumer(&self) -> &str {
        &self.consumer
    }

    fn prepare(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            match self.version().await? {
                Some(v) if v == version() => Ok(()),
                Some(_) => {
                    tracing::info!(index = %self.index, "search index was made by another version; recreating it");
                    self.reset().await
                }
                None => self.create().await,
            }
        })
    }

    fn upsert<'a>(&'a self, docs: &'a [SearchDoc]) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            for chunk in docs.chunks(BATCH) {
                // One operation for all entities: a pair per entity is many
                // times slower.
                let ids: Vec<EntityId> = chunk.iter().map(|d| d.id).collect();
                let mut update = self.delete_op(&ids);
                update.push_str(" ;\nINSERT DATA {\n");
                for d in chunk {
                    update.push_str(&self.triples(d)?);
                }
                update.push('}');
                self.run_update(&update).await?;
            }
            Ok(())
        })
    }

    fn delete<'a>(&'a self, ids: &'a [EntityId]) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            for chunk in ids.chunks(BATCH) {
                self.run_update(&self.delete_op(chunk)).await?;
            }
            Ok(())
        })
    }

    fn reset(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            self.remove_all().await?;
            self.create().await
        })
    }

    fn drop_index(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(self.remove_all())
    }

    /// Turtle for `qlever-index`. The version is in every part: the same
    /// triple again changes nothing.
    fn bulk_text(&self, docs: &[SearchDoc]) -> Option<Result<String, ApiError>> {
        let mut text = self.version_triple();
        for d in docs {
            match self.triples(d) {
                Ok(t) => text.push_str(&t),
                Err(e) => return Some(Err(e)),
            }
        }
        Some(Ok(text))
    }

    fn count(&self) -> BoxFuture<'_, Result<Option<u64>, ApiError>> {
        Box::pin(async move {
            if self.version().await?.is_none() {
                return Ok(None);
            }
            let rows = self
                .select(&format!(
                    "SELECT (COUNT(?e) AS ?n) {{ ?e {} ?k }}",
                    self.iri("kind")
                ))
                .await?;
            Ok(rows.first().and_then(|r| r[0].parse().ok()))
        })
    }

    fn describe(&self) -> String {
        format!("qlever index {} at {}", self.index, self.url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_words() {
        assert_eq!(literal("a\"b\\c\nd"), r#""a\"b\\c\nd""#);
        assert_eq!(
            words("o'brien, 100% snake_case"),
            ["o", "brien", "100", "snake", "case"]
        );
        assert_eq!(words("हिन्दी भाषा"), ["हिन्दी", "भाषा"]);
        assert!(words("% _").is_empty());
    }
}

//! The order every external search engine's results are put into.
//!
//! Engines find candidates; this module ranks them into the groups the API
//! promises whatever the engine: a label or alias equal to the text (1), one
//! that starts with it (2), one that contains it (3), the same for statement
//! values (4, 5, 6), then candidates only the engine found (7: typos in a
//! label or alias). Within a group labels come before aliases, shorter texts
//! first, then the engine's own order. Pure; no I/O.
//!
//! A candidate is the engine's copy of the search document: `labels` and
//! `aliases` arrays of `{lang, text, norm}`, `values` of
//! `{property, lang?, text, norm}`.

use olobase_core::lang::{fold_accents, normalize};
use olobase_core::{EntityId, LangTag};
use serde_json::Value;

use crate::search::{Facet, FacetCounts, Match, SearchHit, SearchQuery, top};

/// The normalized query texts: one per distinct case folding of the
/// language chain plus `en`, and the one to send to the engine (the first
/// language's).
pub fn queries(text: &str, langs: &[LangTag]) -> (String, Vec<String>) {
    let text = text.trim();
    let mut all: Vec<String> = langs.iter().map(|l| normalize(text, l)).collect();
    let en: LangTag = "en".parse().expect("valid language tag");
    all.push(normalize(text, &en));
    let main = all[0].clone();
    all.sort();
    all.dedup();
    (main, all)
}

/// Whether the text has a letter or digit: without one an engine may
/// match everything, so only real matches (groups 1–6) are kept.
pub fn searchable(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// How well a term matches one of the query texts: 1 equal, 2 starts
/// with, 3 contains; `None` if it contains none.
pub fn rank_of(norm: &str, queries: &[String]) -> Option<u8> {
    queries
        .iter()
        .filter_map(|q| {
            if norm == q {
                Some(1)
            } else if norm.starts_with(q.as_str()) {
                Some(2)
            } else if norm.contains(q.as_str()) {
                Some(3)
            } else {
                None
            }
        })
        .min()
}

/// [`rank_of`] for a query and term compared without accents
/// ([`fold_accents`]), for engines that search that way. Only asked if the
/// term does not match as spelled.
fn folded_rank(norm: &str, folded: Option<&[String]>) -> Option<u8> {
    rank_of(&fold_accents(norm), folded?)
}

/// Where the engine says it matched: field rank (0 label, 1 alias) and the
/// index in that array.
pub type Hint = (u8, usize);

/// The group of an engine-only (typo) match.
pub const TYPO: u8 = 7;

/// Added to the field rank of a match that ignores accents.
const ACCENTS: u8 = 3;

/// (match type, array, field rank, group offset): values rank after labels
/// and aliases.
const FIELDS: [(&str, &str, u8, u8); 3] = [
    ("label", "labels", 0, 0),
    ("alias", "aliases", 1, 0),
    ("value", "values", 2, 3),
];

fn term_match(doc: &Value, list: &str, field: &str, i: usize) -> Option<Match> {
    let t = &doc[list][i];
    Some(Match {
        property: t["property"].as_str().map(str::to_owned),
        ..Match::new(
            field,
            t["lang"].as_str().map(str::to_owned),
            t["text"].as_str()?,
        )
    })
}

/// The best label, alias or value of a candidate: `(group, field rank,
/// length, match)`. For a typo match (labels and aliases only): the
/// engine's hint, else the term closest to a query. With `folded` (the
/// queries without accents) a term may also match without its accents: same
/// groups, after the terms that match as spelled.
pub fn best_match(
    doc: &Value,
    queries: &[String],
    folded: Option<&[String]>,
    hint: Option<Hint>,
) -> Option<(u8, u8, usize, Match)> {
    let mut best: Option<(u8, u8, usize, Match)> = None;
    // (distance, field rank, field, list, index)
    let mut closest: Option<(usize, u8, &str, &str, usize)> = None;
    for (field, list, field_rank, offset) in FIELDS {
        for (i, t) in doc[list].as_array().into_iter().flatten().enumerate() {
            let (Some(text), Some(norm)) = (t["text"].as_str(), t["norm"].as_str()) else {
                continue;
            };
            let spelled = rank_of(norm, queries).map(|r| (r, field_rank));
            let accents = || folded_rank(norm, folded).map(|r| (r, field_rank + ACCENTS));
            if let Some((rank, field_rank)) = spelled.or_else(accents) {
                let key = (rank + offset, field_rank, text.chars().count());
                if best.as_ref().is_none_or(|b| key < (b.0, b.1, b.2)) {
                    best = term_match(doc, list, field, i).map(|m| (key.0, key.1, key.2, m));
                }
            } else if offset == 0 {
                let d = distance(norm, queries);
                if closest.is_none_or(|c| (d, field_rank) < (c.0, c.1)) {
                    closest = Some((d, field_rank, field, list, i));
                }
            }
        }
    }
    best.or_else(|| {
        let (field_rank, m) = match hint {
            Some((fr, i)) if fr < 2 => {
                let (field, list, _, _) = FIELDS[fr as usize];
                (fr, term_match(doc, list, field, i)?)
            }
            _ => {
                let (_, fr, field, list, i) = closest?;
                (fr, term_match(doc, list, field, i)?)
            }
        };
        Some((TYPO, field_rank, m.text.chars().count(), m))
    })
}

/// The smallest edit distance between a query and any word of the term.
fn distance(norm: &str, queries: &[String]) -> usize {
    queries
        .iter()
        .flat_map(|q| norm.split_whitespace().map(move |w| levenshtein(w, q)))
        .min()
        .unwrap_or(usize::MAX)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

/// Facet counts over candidates (engine documents with `kind` and `types`),
/// for when the engine's own counts cannot be used.
pub fn local_facets(q: &SearchQuery, docs: &[&Value]) -> FacetCounts {
    let count = |field: &str| {
        let mut counts: Vec<(String, u64)> = Vec::new();
        for d in docs {
            let values: Vec<String> = match &d[field] {
                Value::String(s) => vec![s.clone()],
                Value::Array(a) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
                _ => Vec::new(),
            };
            for v in values {
                match counts.iter_mut().find(|(x, _)| *x == v) {
                    Some(e) => e.1 += 1,
                    None => counts.push((v, 1)),
                }
            }
        }
        top(counts)
    };
    FacetCounts {
        kind: q.facets.contains(&Facet::Kind).then(|| count("kind")),
        types: q.facets.contains(&Facet::Type).then(|| count("types")),
    }
}

/// Orders the candidates (in the engine's order) and returns one page.
pub fn order<'a>(
    candidates: impl IntoIterator<Item = (EntityId, &'a Value, Option<Hint>)>,
    queries: &[String],
    folded: Option<&[String]>,
    searchable: bool,
    offset: i64,
    limit: i64,
) -> Vec<SearchHit> {
    let mut ranked: Vec<(u8, u8, usize, usize, SearchHit)> = Vec::new();
    for (order, (id, doc, hint)) in candidates.into_iter().enumerate() {
        let Some((rank, field_rank, len, matched)) = best_match(doc, queries, folded, hint) else {
            continue;
        };
        if rank == TYPO && !searchable {
            continue;
        }
        ranked.push((rank, field_rank, len, order, SearchHit { id, matched }));
    }
    ranked.sort_by_key(|r| (r.0, r.1, r.2, r.3));
    ranked
        .into_iter()
        .skip(usize::try_from(offset).unwrap_or(0))
        .take(usize::try_from(limit).unwrap_or(0))
        .map(|r| r.4)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn q(s: &str) -> Vec<String> {
        vec![s.to_owned()]
    }

    #[test]
    fn groups() {
        assert_eq!(rank_of("istanbul", &q("istanbul")), Some(1));
        assert_eq!(rank_of("istanbul university", &q("istanbul")), Some(2));
        assert_eq!(rank_of("old istanbul", &q("istanbul")), Some(3));
        assert_eq!(rank_of("ankara", &q("istanbul")), None);
        assert_eq!(levenshtein("constantinopel", "constantinople"), 2);
    }

    #[test]
    fn best_matches() {
        let doc = json!({
            "labels": [{ "lang": "en", "text": "Istanbul", "norm": "istanbul" }],
            "aliases": [
                { "lang": "en", "text": "Old Town", "norm": "old town" },
                { "lang": "en", "text": "Constantinople", "norm": "constantinople" }
            ],
        });
        let (rank, fr, _, m) = best_match(&doc, &q("constantin"), None, None).unwrap();
        assert_eq!((rank, fr, m.text.as_str()), (2, 1, "Constantinople"));
        // A typo: the closest term without a hint, the hinted one with it.
        let (rank, _, _, m) = best_match(&doc, &q("constantinopel"), None, None).unwrap();
        assert_eq!((rank, m.text.as_str()), (TYPO, "Constantinople"));
        let (_, _, _, m) = best_match(&doc, &q("constantinopel"), None, Some((1, 0))).unwrap();
        assert_eq!(m.text, "Old Town");
    }

    #[test]
    fn accents() {
        let doc = |t: &str| json!({ "labels": [{ "lang": "tr", "text": t, "norm": t }] });
        let rank = |t: &str, q: &str| {
            let folded = [fold_accents(q)];
            best_match(&doc(t), &[q.to_owned()], Some(&folded), None).map(|m| (m.0, m.1))
        };
        assert_eq!(rank("güvenç", "güvenç"), Some((1, 0)));
        assert_eq!(rank("guvenc", "güvenç"), Some((1, ACCENTS)));
        assert_eq!(rank("güvenç ailesi", "guvenc"), Some((2, ACCENTS)));
    }

    #[test]
    fn orders_and_pages() {
        let a =
            json!({ "labels": [{ "lang": "en", "text": "Old Istanbul", "norm": "old istanbul" }] });
        let b = json!({ "labels": [{ "lang": "en", "text": "Istanbul", "norm": "istanbul" }] });
        let c = json!({ "labels": [{ "lang": "en", "text": "Ankara", "norm": "ankara" }] });
        let ids: Vec<EntityId> = ["E1", "E2", "E3"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let cands = || vec![(ids[0], &a, None), (ids[1], &b, None), (ids[2], &c, None)];
        let page = order(cands(), &q("istanbul"), None, true, 0, 10);
        let got: Vec<String> = page.iter().map(|h| h.id.to_string()).collect();
        assert_eq!(got, ["E2", "E1", "E3"]);
        // Not searchable: only real matches.
        assert_eq!(order(cands(), &q("istanbul"), None, false, 0, 10).len(), 2);
        assert_eq!(
            order(cands(), &q("istanbul"), None, true, 1, 1)[0]
                .id
                .to_string(),
            "E1"
        );
    }
}

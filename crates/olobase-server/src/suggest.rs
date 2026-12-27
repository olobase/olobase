//! "Did you mean": a corrected search text when a search finds nothing.
//!
//! Works the same with every search engine. The words of all labels and
//! aliases are in PostgreSQL (`search_word`), kept by [`WordIndex`], a
//! [`SearchIndexer`] that the search worker feeds from `change_log`. Writing
//! them with the entity instead would make concurrent writes wait for each
//! other on common words.
//!
//! [`suggest`] replaces the words nobody has used by the closest known ones
//! (edit distance, a swap of two letters counts as one edit) and only
//! returns a text that the search engine finds something for.

use std::collections::BTreeSet;

use olobase_core::lang::{fold_accents, is_word_char};
use olobase_core::{EntityId, SearchDoc};
use sqlx::PgPool;

use crate::error::ApiError;
use crate::search::{BoxFuture, SearchIndex, SearchIndexer, SearchQuery};

/// Words with fewer letters are not corrected.
const MIN_WORD: usize = 3;
/// Longer words are not indexed.
const MAX_WORD: usize = 50;
/// Longer texts get no suggestion.
const MAX_WORDS: usize = 8;
/// Corrections tried with the search engine.
const TRIES: usize = 3;

/// Whether the word can be corrected: not a number or a code (`Q1234`).
fn is_correctable(word: &str) -> bool {
    let n = word.chars().count();
    (MIN_WORD..=MAX_WORD).contains(&n) && !word.chars().any(char::is_numeric)
}

/// Splits into runs of word characters and what is between them.
fn split(text: &str) -> Vec<(bool, String)> {
    let mut parts: Vec<(bool, String)> = Vec::new();
    for c in text.chars() {
        let word = is_word_char(c);
        match parts.last_mut() {
            Some((w, s)) if *w == word => s.push(c),
            _ => parts.push((word, c.to_string())),
        }
    }
    parts
}

/// Edits allowed for a word of this many letters.
fn max_distance(len: usize) -> usize {
    match len {
        0..=5 => 1,
        6..=11 => 2,
        _ => 3,
    }
}

/// Edit distance where swapping two neighbours is one edit (optimal string
/// alignment).
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut before: Vec<usize> = Vec::new();
    let mut last: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let mut d = (last[j - 1] + usize::from(a[i - 1] != b[j - 1]))
                .min(last[j] + 1)
                .min(row[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(before[j - 2] + 1);
            }
            row.push(d);
        }
        before = std::mem::replace(&mut last, row);
    }
    last[b.len()]
}

/// `LIKE` patterns for every word one edit away. The word has only word
/// characters, so nothing needs escaping.
fn one_edit(word: &str) -> Vec<String> {
    let c: Vec<char> = word.chars().collect();
    let text = |a: &[char], mid: &str, b: &[char]| -> String {
        a.iter()
            .copied()
            .chain(mid.chars())
            .chain(b.iter().copied())
            .collect()
    };
    let mut out = BTreeSet::new();
    for i in 0..=c.len() {
        out.insert(text(&c[..i], "_", &c[i..])); // a letter is missing
        if i < c.len() {
            out.insert(text(&c[..i], "_", &c[i + 1..])); // a wrong letter
            out.insert(text(&c[..i], "", &c[i + 1..])); // one too many
        }
        if i + 1 < c.len() {
            let swapped = format!("{}{}", c[i + 1], c[i]);
            out.insert(text(&c[..i], &swapped, &c[i + 2..]));
        }
    }
    out.into_iter().collect()
}

/// The closest known words, best first; empty if none is close enough.
async fn corrections(pool: &PgPool, word: &str) -> Result<Vec<String>, sqlx::Error> {
    let fold = fold_accents(word);
    let len = fold.chars().count();
    // `persistent(false)`: PostgreSQL plans the query for these patterns. For
    // a prepared statement it settles after a few calls on one plan for all,
    // which reads the whole table instead of the trigram index.
    let mut rows: Vec<(String, String)> =
        sqlx::query_as("SELECT fold, norm FROM search_word WHERE fold LIKE ANY($1) LIMIT 500")
            .bind(one_edit(&fold))
            .persistent(false)
            .fetch_all(pool)
            .await?;
    if rows.is_empty() && max_distance(len) > 1 {
        rows = sqlx::query_as(
            "SELECT fold, norm FROM search_word WHERE fold % $1
             ORDER BY similarity(fold, $1) DESC, fold, norm LIMIT 200",
        )
        .bind(&fold)
        .persistent(false)
        .fetch_all(pool)
        .await?;
    }
    let first = fold.chars().next();
    let mut ranked: Vec<_> = rows
        .into_iter()
        .map(|(f, norm)| {
            let edits = distance(&fold, &f);
            // The first letter is rarely wrong.
            let key = (edits, f.chars().next() != first, distance(word, &norm));
            (key, norm)
        })
        .filter(|(key, _)| key.0 <= max_distance(len))
        .collect();
    ranked.sort();
    ranked.truncate(TRIES);
    Ok(ranked.into_iter().map(|(_, norm)| norm).collect())
}

/// Whether some label or alias has the word (for the last word of a text:
/// one that starts with it).
async fn is_known(pool: &PgPool, word: &str, last: bool) -> Result<bool, sqlx::Error> {
    let fold = fold_accents(word);
    // A range, not `LIKE`: for a word that is not there PostgreSQL would
    // rather read the whole table.
    let end = if last {
        format!("{fold}\u{10ffff}")
    } else {
        fold.clone()
    };
    let (known,): (bool,) =
        sqlx::query_as("SELECT EXISTS (SELECT 1 FROM search_word WHERE fold >= $1 AND fold <= $2)")
            .bind(&fold)
            .bind(end)
            .fetch_one(pool)
            .await?;
    Ok(known)
}

/// A corrected text for a query that found nothing, if there is one that
/// finds something with the same filters.
pub async fn suggest(
    pool: &PgPool,
    index: &dyn SearchIndex,
    q: &SearchQuery,
) -> Result<Option<String>, ApiError> {
    let (text, _) = crate::rank::queries(&q.text, &q.langs);
    let parts = split(&text);
    let last = parts.iter().rposition(|(word, _)| *word);
    if parts.iter().filter(|(word, _)| *word).count() > MAX_WORDS {
        return Ok(None);
    }
    let mut options: Vec<Vec<String>> = Vec::with_capacity(parts.len());
    let mut corrected = false;
    for (i, (word, s)) in parts.iter().enumerate() {
        let mut list = Vec::new();
        if *word && is_correctable(s) && !is_known(pool, s, Some(i) == last).await? {
            list = corrections(pool, s).await?;
            corrected |= !list.is_empty();
        }
        if list.is_empty() {
            list.push(s.clone());
        }
        options.push(list);
    }
    if !corrected {
        return Ok(None);
    }
    let mut tried = BTreeSet::new();
    for n in 0..TRIES {
        let text: String = options
            .iter()
            .map(|list| list[n.min(list.len() - 1)].as_str())
            .collect();
        if !tried.insert(text.clone()) {
            continue;
        }
        let check = SearchQuery {
            text,
            kind: q.kind,
            langs: q.langs.clone(),
            limit: 1,
            offset: 0,
            types: q.types.clone(),
            exclude: Vec::new(),
            type_property: None,
            facets: Vec::new(),
        };
        if !index.search(&check).await?.hits.is_empty() {
            return Ok(Some(check.text));
        }
    }
    Ok(None)
}

/// Keeps `search_word` up to date.
pub struct WordIndex {
    pub pool: PgPool,
}

impl SearchIndexer for WordIndex {
    fn consumer(&self) -> &str {
        "search:words:v1"
    }

    fn prepare(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async { Ok(()) })
    }

    fn upsert<'a>(&'a self, docs: &'a [SearchDoc]) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            let words: BTreeSet<(String, String)> = docs
                .iter()
                .flat_map(|d| d.labels.iter().chain(&d.aliases))
                .flat_map(|t| split(&t.norm))
                .filter(|(word, s)| *word && is_correctable(s))
                .map(|(_, s)| (fold_accents(&s), s))
                .collect();
            let (folds, norms): (Vec<String>, Vec<String>) = words.into_iter().unzip();
            sqlx::query(
                "INSERT INTO search_word (fold, norm) SELECT * FROM UNNEST($1::text[], $2::text[])
                 ON CONFLICT DO NOTHING",
            )
            .bind(&folds)
            .bind(&norms)
            .execute(&self.pool)
            .await?;
            Ok(())
        })
    }

    /// Words stay: other entities may have them, and [`suggest`] checks.
    fn delete<'a>(&'a self, _: &'a [EntityId]) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async { Ok(()) })
    }

    fn reset(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        self.drop_index()
    }

    fn drop_index(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async {
            sqlx::query("DELETE FROM search_word")
                .execute(&self.pool)
                .await?;
            Ok(())
        })
    }

    fn count(&self) -> BoxFuture<'_, Result<Option<u64>, ApiError>> {
        Box::pin(async {
            let (n,): (i64,) = sqlx::query_as("SELECT count(*) FROM search_word")
                .fetch_one(&self.pool)
                .await?;
            Ok(Some(n as u64))
        })
    }

    fn describe(&self) -> String {
        "words in PostgreSQL".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances() {
        assert_eq!(distance("guvnec", "guvenc"), 1); // swapped
        assert_eq!(distance("istnbul", "istanbul"), 1);
        assert_eq!(distance("constantinopel", "constantinople"), 1);
        assert_eq!(distance("abc", ""), 3);
        assert_eq!(distance("kitap", "kebap"), 2);
    }

    #[test]
    fn patterns_and_words() {
        let p = one_edit("abc");
        for x in ["_abc", "abc_", "_bc", "a_c", "bc", "ab", "bac", "acb"] {
            assert!(p.iter().any(|y| y == x), "{x} in {p:?}");
        }
        assert_eq!(
            split("old-town!"),
            [
                (true, "old".into()),
                (false, "-".into()),
                (true, "town".into()),
                (false, "!".into())
            ]
        );
        assert!(!is_correctable("q1234") && !is_correctable("of") && is_correctable("ada"));
    }
}

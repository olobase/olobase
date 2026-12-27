//! Language tags (BCP 47), fallback chains and language-aware normalisation.
//!
//! Rule 8: text comparison and search never use plain `to_lowercase()`.
//! [`normalize`] produces the `term.norm` value: NFC + language-aware lower
//! case (Turkish / Azerbaijani `I → ı`, `İ → i`) + collapsed whitespace.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::ParseError;

/// A BCP 47 language tag such as `tr`, `en`, `de-AT` or `zh-Hans`.
///
/// Tags are stored in their canonical case: language subtag lower case,
/// script subtag title case (`Hans`), region subtag upper case (`AT`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LangTag(String);

impl LangTag {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The primary language subtag: `de` for `de-AT`.
    pub fn primary(&self) -> &str {
        self.0.split('-').next().unwrap_or(&self.0)
    }

    /// The tag with its last subtag removed: `de-AT` → `de`,
    /// `zh-Hans-CN` → `zh-Hans`, `de` → `None`.
    pub fn parent(&self) -> Option<LangTag> {
        self.0.rfind('-').map(|i| LangTag(self.0[..i].to_owned()))
    }
}

impl FromStr for LangTag {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ParseError::LangTag(s.to_owned());
        let mut parts = Vec::new();
        for (i, sub) in s.split('-').enumerate() {
            if sub.is_empty() || sub.len() > 8 || !sub.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return Err(err());
            }
            let canonical = if i == 0 {
                // Primary language subtag: 2–3 letters (or 5–8 for registered ones).
                if !sub.bytes().all(|b| b.is_ascii_alphabetic()) || sub.len() == 4 || sub.len() < 2
                {
                    return Err(err());
                }
                sub.to_ascii_lowercase()
            } else if sub.len() == 4 && sub.bytes().all(|b| b.is_ascii_alphabetic()) {
                // Script subtag: title case.
                let lower = sub.to_ascii_lowercase();
                let mut chars = lower.chars();
                let first = chars
                    .next()
                    .map(|c| c.to_ascii_uppercase())
                    .unwrap_or_default();
                std::iter::once(first).chain(chars).collect()
            } else if (sub.len() == 2 && sub.bytes().all(|b| b.is_ascii_alphabetic()))
                || (sub.len() == 3 && sub.bytes().all(|b| b.is_ascii_digit()))
            {
                // Region subtag: upper case.
                sub.to_ascii_uppercase()
            } else {
                sub.to_ascii_lowercase()
            };
            parts.push(canonical);
        }
        Ok(LangTag(parts.join("-")))
    }
}

impl fmt::Display for LangTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for LangTag {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for LangTag {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

// ---------------------------------------------------------------------------
// Normalisation
// ---------------------------------------------------------------------------

/// Languages whose lower-casing maps dotted / dotless I differently.
fn uses_turkic_casing(lang: &LangTag) -> bool {
    matches!(lang.primary(), "tr" | "az" | "crh" | "tt" | "ba" | "kk")
}

/// Normalises a text for comparison and search (`term.norm`):
/// Unicode NFC, language-aware lower case, surrounding whitespace removed and
/// inner whitespace runs collapsed to a single space.
///
/// ```
/// use olobase_core::lang::{normalize, LangTag};
/// let tr: LangTag = "tr".parse().unwrap();
/// assert_eq!(normalize("İSTANBUL", &tr), "istanbul");
/// assert_eq!(normalize("ISPARTA", &tr), "ısparta");
/// ```
pub fn normalize(text: &str, lang: &LangTag) -> String {
    use unicode_normalization::UnicodeNormalization;

    let turkic = uses_turkic_casing(lang);
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    // NFC first, so that `I` + combining dot above (U+0307) becomes `İ`.
    for c in text.nfc() {
        if c.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        match c {
            'I' if turkic => out.push('ı'),
            'İ' if turkic => out.push('i'),
            // Final sigma folds to σ (as in Unicode case folding), so that
            // "ΟΔΟΣ" and "οδος" compare equal.
            'ς' => out.push('σ'),
            _ => out.extend(c.to_lowercase()),
        }
    }
    // Lower-casing can produce decomposed sequences (e.g. `İ` → `i` + U+0307
    // outside Turkic languages); recompose.
    out.nfc().collect()
}

/// A normalized text without accents, for accent-free search: `güvenç` →
/// `guvenc`, `ılgın` → `ilgin`, `straße` → `strasse`. Two texts that differ
/// only in accents fold to the same. Marks that are part of a letter outside
/// the Latin and Greek scripts are kept (`й`, `が`, Indic vowel signs).
///
/// ```
/// use olobase_core::lang::fold_accents;
/// assert_eq!(fold_accents("güvenç"), "guvenc");
/// assert_eq!(fold_accents("йод"), "йод");
/// ```
pub fn fold_accents(norm: &str) -> String {
    use unicode_normalization::UnicodeNormalization;

    let mut out = String::with_capacity(norm.len());
    // Whether marks after the current base letter are dropped.
    let mut drop_marks = false;
    for c in norm.nfd() {
        if matches!(c, '\u{300}'..='\u{36f}') {
            if !drop_marks {
                out.push(c);
            }
            continue;
        }
        // Latin up to IPA, Greek, and their extended blocks.
        drop_marks =
            matches!(c, '\0'..='\u{24f}' | '\u{370}'..='\u{3ff}' | '\u{1e00}'..='\u{1fff}');
        match c {
            'ı' => out.push('i'),
            'ß' => out.push_str("ss"),
            'æ' => out.push_str("ae"),
            'œ' => out.push_str("oe"),
            'ø' => out.push('o'),
            'đ' => out.push('d'),
            'ł' => out.push('l'),
            'þ' => out.push_str("th"),
            _ => out.push(c),
        }
    }
    out.nfc().collect()
}

/// Whether a character belongs to a word: letters, digits, and the marks
/// that belong to letters (so that `हिन्दी` is one word).
pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || unicode_normalization::char::is_combining_mark(c)
}

// ---------------------------------------------------------------------------
// Fallback
// ---------------------------------------------------------------------------

/// Builds the fallback chain for a requested language: the tag itself, its
/// parents (`de-AT` → `de`), then the configured defaults, without duplicates.
///
/// The final "any language" step is not part of the chain; see [`pick`].
pub fn fallback_chain(requested: &LangTag, defaults: &[LangTag]) -> Vec<LangTag> {
    let mut chain = vec![requested.clone()];
    let mut current = requested.parent();
    while let Some(tag) = current {
        current = tag.parent();
        chain.push(tag);
    }
    for d in defaults {
        if !chain.contains(d) {
            chain.push(d.clone());
        }
    }
    chain
}

/// Picks a value from a per-language map following `chain`; if no language in
/// the chain has a value, returns the first available one (`any`).
pub fn pick<'a, V>(
    map: &'a std::collections::BTreeMap<LangTag, V>,
    chain: &[LangTag],
) -> Option<(&'a LangTag, &'a V)> {
    chain
        .iter()
        .find_map(|tag| map.get_key_value(tag))
        .or_else(|| map.iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_case() {
        assert_eq!("TR".parse::<LangTag>().unwrap().as_str(), "tr");
        assert_eq!("de-at".parse::<LangTag>().unwrap().as_str(), "de-AT");
        assert_eq!("zh-hans".parse::<LangTag>().unwrap().as_str(), "zh-Hans");
        assert_eq!("es-419".parse::<LangTag>().unwrap().as_str(), "es-419");
    }

    fn tag(s: &str) -> LangTag {
        s.parse().unwrap()
    }

    #[test]
    fn turkish_dotted_and_dotless_i() {
        let tr = tag("tr");
        assert_eq!(normalize("İstanbul", &tr), "istanbul");
        assert_eq!(normalize("ISPARTA", &tr), "ısparta");
        assert_eq!(normalize("IĞDIR", &tr), "ığdır");
        assert_eq!(normalize("ılık", &tr), "ılık", "already lower case");
        assert_eq!(normalize("İstanbul", &tag("az")), "istanbul");
        assert_eq!(
            normalize("ISTANBUL", &tag("tr-CY")),
            "ıstanbul",
            "regional tags too"
        );
    }

    #[test]
    fn non_turkish_i() {
        let en = tag("en");
        assert_eq!(normalize("ISTANBUL", &en), "istanbul");
        // Outside Turkic languages `İ` lower-cases to `i` + combining dot (Unicode default).
        assert_eq!(normalize("İ", &en), "i\u{307}");
    }

    #[test]
    fn nfc_and_whitespace() {
        let tr = tag("tr");
        // `I` + U+0307 (combining dot above) is the same as `İ`.
        assert_eq!(normalize("I\u{307}stanbul", &tr), "istanbul");
        // `e` + U+0301 composes to `é`.
        assert_eq!(normalize("Cafe\u{301}", &tag("fr")), "café");
        assert_eq!(
            normalize("  Ada \t\n  Lovelace  ", &tag("en")),
            "ada lovelace"
        );
        let el = tag("el");
        assert_eq!(
            normalize("ΟΔΟΣ", &el),
            normalize("οδος", &el),
            "Greek final sigma"
        );
    }

    #[test]
    fn fallback() {
        let chain = fallback_chain(&tag("de-AT"), &[tag("en")]);
        assert_eq!(chain, [tag("de-AT"), tag("de"), tag("en")]);
        let chain = fallback_chain(&tag("en"), &[tag("en")]);
        assert_eq!(chain, [tag("en")], "no duplicates");
        let chain = fallback_chain(&tag("zh-Hans-CN"), &[]);
        assert_eq!(chain, [tag("zh-Hans-CN"), tag("zh-Hans"), tag("zh")]);

        let mut labels = std::collections::BTreeMap::new();
        labels.insert(tag("de"), "Wien");
        labels.insert(tag("fr"), "Vienne");
        let chain = fallback_chain(&tag("de-AT"), &[tag("en")]);
        assert_eq!(pick(&labels, &chain).map(|(_, v)| *v), Some("Wien"));
        let chain = fallback_chain(&tag("tr"), &[tag("en")]);
        assert_eq!(
            pick(&labels, &chain).map(|(_, v)| *v),
            Some("Wien"),
            "any language as last resort"
        );
        assert!(pick(&std::collections::BTreeMap::<LangTag, &str>::new(), &chain).is_none());
    }

    #[test]
    fn rejects_malformed() {
        for bad in [
            "",
            "-",
            "t",
            "tr-",
            "tr--TR",
            "1a",
            "toolongsubtag",
            "tr_TR",
            "abcd",
        ] {
            assert!(
                bad.parse::<LangTag>().is_err(),
                "`{bad}` should be rejected"
            );
        }
    }
}

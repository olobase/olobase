//! The documentation (docs.olobase.org) inside the server, so that a language
//! model can read the sections it needs, and those of the running version.
//! `scripts/update-docs.py` writes `documentation.json` from the olobase-docs
//! repository.

use std::fmt::Write;
use std::sync::LazyLock;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Section {
    /// Address below the documentation site, e.g. `guide/concepts/schemas#subtypes`;
    /// without `#` the beginning of a page.
    pub path: String,
    /// Title of the page.
    pub page: String,
    pub title: String,
    /// 1 for the beginning of a page, 2 and more for its headings.
    level: u8,
    /// Markdown, without that of the sections below it.
    text: String,
}

static SECTIONS: LazyLock<Vec<Section>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("documentation.json")).expect("tested: valid")
});

/// What there is to read: a line for each page, with its sections. The same
/// for everyone, so that providers can cache it.
pub fn outline() -> &'static str {
    static OUTLINE: LazyLock<String> = LazyLock::new(|| {
        let mut out = String::new();
        for s in SECTIONS.iter() {
            if let Some((_, anchor)) = s.path.split_once('#') {
                write!(out, " #{anchor}").expect("a string");
            } else {
                // Its text begins with the description of the page.
                let about = s.text.lines().next().unwrap_or_default();
                write!(out, "\n{} ({}. {about})", s.path, s.title).expect("a string");
            }
        }
        out.trim_start().to_owned()
    });
    &OUTLINE
}

/// A section with everything below it, a whole page for the path of a page.
/// At most about `max` characters. `None`: there is no such section.
pub fn read(path: &str, max: usize) -> Option<(&'static Section, String)> {
    let path = path.trim_matches('/');
    let at = SECTIONS.iter().position(|s| s.path == path)?;
    let first = &SECTIONS[at];
    let below = SECTIONS[at + 1..]
        .iter()
        .take_while(|s| s.level > first.level);
    let mut out = format!("# {}\n", first.title);
    for s in std::iter::once(first).chain(below) {
        if s.path != first.path {
            write!(out, "\n{} {}\n", "#".repeat(s.level.into()), s.title).expect("a string");
        }
        out += &s.text;
        out.push('\n');
    }
    if let Some((end, _)) = out.char_indices().nth(max) {
        out.truncate(end);
        out += "\n(It is longer; the rest is cut off here. Its sections can be read one by one.)\n";
    }
    Some((first, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outline_and_sections_fit_together() {
        let mut pages = 0;
        for line in outline().lines() {
            pages += 1;
            let page = line.split(' ').next().unwrap();
            assert!(read(page, 100).is_some(), "{page}");
            for anchor in line
                .split(' ')
                .filter(|w| w.starts_with('#') && w.len() > 1)
            {
                assert!(
                    read(&format!("{page}{anchor}"), 100).is_some(),
                    "{page}{anchor}"
                );
            }
        }
        assert!(pages > 30, "{pages}");
        // It goes along with every question.
        assert!(outline().len() < 16_000, "{}", outline().len());
    }

    #[test]
    fn reads_a_section_with_those_below() {
        let (s, text) = read("/guide/concepts/schemas#subtypes", 8_000).unwrap();
        assert_eq!((s.page.as_str(), s.title.as_str()), ("Schemas", "Subtypes"));
        assert!(text.starts_with("# Subtypes\n") && text.contains("subclass_of"));
        assert!(!text.contains("\n## "), "only this section: {text}");

        let (_, page) = read("guide/concepts/schemas", 100_000).unwrap();
        assert!(page.contains("# Subtypes\n") && page.contains("\n## "));
        let (_, start) = read("guide/concepts/schemas", 500).unwrap();
        assert!(start.contains("cut off") && start.chars().count() < 600);

        assert!(read("guide/concepts/nothing", 500).is_none());
        assert!(read("", 500).is_none());
    }
}

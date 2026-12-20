//! Helpers of the public, read-only `/sparql` endpoint.

use olobase_core::rdf::Namespaces;

/// `PREFIX` lines for the installation's vocabulary. Prepended to every
/// query, so users can write `obd:P1` without declaring it. A query may
/// declare the same prefix again: in SPARQL the later declaration wins.
pub fn prologue(ns: &Namespaces) -> String {
    ns.prefixes()
        .into_iter()
        .map(|(p, iri)| format!("PREFIX {p}: <{iri}>\n"))
        .collect()
}

/// `true` if the query uses the `SERVICE` keyword (federated query) outside
/// of strings, IRIs and comments. Second line of defence: QLever itself runs
/// with `--service-allowed-iri-prefixes -` (docs/QLEVER-QUESTIONS.md, 6).
pub fn uses_service(query: &str) -> bool {
    let b = query.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            q @ (b'"' | b'\'') => {
                let long = b[i..].starts_with(&[q, q, q]);
                i += if long { 3 } else { 1 };
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if long {
                        if b[i..].starts_with(&[q, q, q]) {
                            i += 2;
                            break;
                        }
                    } else if b[i] == q || b[i] == b'\n' {
                        break;
                    }
                    i += 1;
                }
            }
            // `<…>` is an IRI only if it holds no character that IRIREF
            // forbids; otherwise `<` is the less-than operator.
            b'<' => {
                let not_iri = |c: u8| {
                    c <= b' '
                        || matches!(
                            c,
                            b'<' | b'>' | b'"' | b'{' | b'}' | b'|' | b'^' | b'`' | b'\\'
                        )
                };
                if let Some(len) = b[i + 1..].iter().position(|&c| not_iri(c))
                    && b[i + 1 + len] == b'>'
                {
                    i += len + 1;
                }
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < b.len()
                    && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'_' | b'-' | b':' | b'.'))
                {
                    i += 1;
                }
                // `ex:service` or `?service` are not the keyword; the scan
                // starts at a letter, so variables are handled by `?`/`$`.
                if query[start..i].eq_ignore_ascii_case("service") {
                    return true;
                }
                continue;
            }
            b'?' | b'$' => {
                i += 1;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::uses_service;

    #[test]
    fn detects_service_keyword() {
        assert!(uses_service("SELECT * { SERVICE <http://x> { ?s ?p ?o } }"));
        assert!(uses_service("select * { service silent <http://x> { } }"));
        assert!(!uses_service(
            "SELECT ?service { ?service ?p \"SERVICE\" } # SERVICE"
        ));
        assert!(!uses_service(
            "SELECT * { ?s <http://ex.org/SERVICE> ex:service }"
        ));
        assert!(!uses_service(
            "SELECT * { ?s ?p ?o FILTER(?o < 3 && ?o > 1) }"
        ));
        assert!(!uses_service("SELECT * { ?s ?p '''a\nSERVICE'''}"));
        assert!(uses_service(
            "SELECT * { ?s ?p ?o FILTER(?o < 3) SERVICE <x> {} }"
        ));
        assert!(uses_service(
            "SELECT * { ?s ?p ?o FILTER(?o<3)SERVICE<x>{} }"
        ));
    }
}

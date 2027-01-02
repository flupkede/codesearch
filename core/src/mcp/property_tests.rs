use super::literal_search::{
    chunk_covers_significant_terms, promote_literal_query, significant_query_terms,
};
use super::{
    contains_symbol_as_word, extract_bm25_query_from_regex, looks_like_code_pattern,
    regex_has_anchorable_token, regex_has_disjunctive_or,
};
use proptest::prelude::*;
use regex::Regex;

/// A short printable-ASCII token: identifiers, operators, punctuation.
fn code_token() -> impl Strategy<Value = String> {
    prop::collection::vec(any::<u8>().prop_map(|b| (b % 95 + 32) as char), 0..20)
        .prop_map(|chars| chars.into_iter().collect())
}

/// User-shaped queries: space-joined code tokens, plus full-chaos strings
/// (regex metachars, unicode, control chars) and the empty query.
fn any_query() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => prop::collection::vec(code_token(), 1..8).prop_map(|t| t.join(" ")),
        2 => any::<String>(),
        1 => Just(String::new()),
    ]
}

/// Document-shaped haystacks: newline-joined token lines, plus chaos.
fn any_haystack() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => prop::collection::vec(code_token(), 0..40).prop_map(|l| l.join("\n")),
        1 => any::<String>(),
    ]
}

/// 1..4 ASCII whitespace chars — everything `\s` matches.
fn whitespace_run() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(&[' ', '\t', '\n', '\r']), 1..4)
        .prop_map(|chars| chars.into_iter().collect())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Whatever the user typed, the auto-promoted pattern compiles: the
    /// `.ok()` degrade in the handler only exists for user-set regexes.
    #[test]
    fn promoted_pattern_always_compiles(query in any_query()) {
        prop_assert!(Regex::new(&promote_literal_query(&query)).is_ok());
    }

    /// Promotion never loses a match: wherever the raw query occurs
    /// verbatim, the promoted regex matches too (escape() pins the text,
    /// \s+ covers the literal spaces at that occurrence).
    #[test]
    fn promoted_regex_matches_every_literal_occurrence(
        (query, prefix, suffix) in (any_query(), any_haystack(), any_haystack()),
    ) {
        let haystack = format!("{prefix}{query}{suffix}");
        let promoted = promote_literal_query(&query);
        let regex = Regex::new(&promoted).expect("promoted patterns always compile");
        prop_assert!(regex.is_match(&haystack));
    }

    /// The widening direction: every literal space in the query matches any
    /// whitespace run in the document — that is the whole point of the
    /// promotion.
    #[test]
    fn query_spaces_match_any_whitespace_run(
        (query, ws) in (any_query(), whitespace_run()),
    ) {
        let haystack = query.split(' ').collect::<Vec<_>>().join(&ws);
        let promoted = promote_literal_query(&query);
        let regex = Regex::new(&promoted).expect("promoted patterns always compile");
        prop_assert!(regex.is_match(&haystack));
    }

    /// The pure query and signature helpers survive arbitrary inputs without
    /// panicking.
    #[test]
    fn pure_literal_helpers_never_panic(
        (query, content) in (any_query(), any_haystack()),
    ) {
        let _ = looks_like_code_pattern(&query);
        let promoted = promote_literal_query(&query);
        let _ = regex_has_anchorable_token(&promoted);
        let _ = regex_has_disjunctive_or(&promoted);
        let _ = extract_bm25_query_from_regex(&query);
        let _ = extract_bm25_query_from_regex(&promoted);
        let _ = contains_symbol_as_word(&content, &query);
        let _ = Regex::new(&promoted);
        let terms = significant_query_terms(&query);
        let _ = chunk_covers_significant_terms(&content, &terms);
    }

    /// Self-consistency of the relaxed-fallback gate: a document always
    /// covers its own significant terms once there are two of them.
    #[test]
    fn content_covers_its_own_significant_terms(content in any_haystack()) {
        let terms = significant_query_terms(&content);
        if terms.len() >= 2 {
            prop_assert!(chunk_covers_significant_terms(&content, &terms));
        }
    }
}

use unicode_normalization::UnicodeNormalization;

fn normalize_lower(s: &str) -> String {
    s.nfc().collect::<String>().to_lowercase()
}

/// Splits `query` into normalized, lowercase whitespace-separated tokens once so callers
/// filtering many items do not re-split and re-normalize the query per item.
pub(crate) fn prepare_tokens(query: &str) -> Vec<String> {
    query.split_whitespace().map(normalize_lower).collect()
}

/// Returns true if every pre-normalized, pre-lowercased token in `tokens` is a
/// case-insensitive ordered subsequence of at least one string in `fields`.
pub(crate) fn fuzzy_match_prepared(tokens: &[String], fields: &[&str]) -> bool {
    if tokens.is_empty() {
        return true;
    }

    let fields_lower: Vec<String> = fields.iter().map(|field| normalize_lower(field)).collect();
    tokens.iter().all(|token_lower| {
        fields_lower
            .iter()
            .any(|haystack| is_subsequence(token_lower, haystack))
    })
}

/// Returns true if every whitespace-separated token in `query` is a case-insensitive
/// ordered subsequence of at least one string in `fields`.
#[cfg(test)]
pub(crate) fn fuzzy_match_fields(query: &str, fields: &[&str]) -> bool {
    fuzzy_match_prepared(&prepare_tokens(query), fields)
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut hay_chars = haystack.chars();
    for needle_ch in needle.chars() {
        if !hay_chars.any(|hay_ch| hay_ch == needle_ch) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_whitespace_query_matches_everything() {
        assert!(fuzzy_match_fields("", &["tokscale"]));
        assert!(fuzzy_match_fields("   \t ", &["tokscale"]));
    }

    #[test]
    fn case_insensitive_ordered_subsequence_matches() {
        assert!(fuzzy_match_fields("thjs", &["threejs"]));
        assert!(fuzzy_match_fields("THJS", &["petrol-img2threejs"]));
        assert!(!fuzzy_match_fields("sjht", &["threejs"]));
    }

    #[test]
    fn multi_token_and_is_order_independent_and_spans_fields() {
        let fields = ["threejs", "/Users/shyin/Desktop/threejs"];
        assert!(fuzzy_match_fields("threejs desktop", &fields));
        assert!(fuzzy_match_fields("dsk thjs", &fields));
        assert!(!fuzzy_match_fields("desktop missing", &fields));
    }

    #[test]
    fn unicode_and_cjk_subsequence_matches() {
        assert!(fuzzy_match_fields("專案測試", &["我的專案-自動化測試"]));
        assert!(fuzzy_match_fields("прк", &["Проект"]));
        assert!(!fuzzy_match_fields("測試專案", &["我的專案-自動化測試"]));
    }

    #[test]
    fn canonically_equivalent_unicode_matches() {
        assert!(fuzzy_match_fields("café", &["cafe\u{301}-app"]));
        assert!(fuzzy_match_fields("cafe\u{301}", &["CAFÉ-app"]));
    }
}

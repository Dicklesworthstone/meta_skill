//! Encode observed text using the CASS word and phrase query grammar.
//!
//! CASS separates punctuation into indexed words, quotes adjacent words, and
//! accepts Boolean operators outside those quotes. Metadata filters are CLI
//! options rather than fabricated `topic:` or `outcome:` fields.
//! https://github.com/Dicklesworthstone/coding_agent_session_search#-query-language-reference

/// Treat authored quotes, backslashes, wildcards and operators as source text.
/// Only literal indexed words enter the phrase; no authored query syntax can
/// escape its quotes. Bound the retrieval anchor without inventing search terms.
pub(crate) fn literal_phrase(text: &str) -> Option<String> {
    let words: Vec<_> = text
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty() && word.len() <= 256)
        .take(12)
        .collect();
    (!words.is_empty()).then(|| format!("\"{}\"", words.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_use_literal_observed_words() {
        assert_eq!(
            literal_phrase("cargo test --all-features"),
            Some("\"cargo test all features\"".into())
        );
        assert_eq!(
            literal_phrase("git diff --stat"),
            Some("\"git diff stat\"".into())
        );
    }

    #[test]
    fn quotes_backslashes_and_operators_cannot_change_query_structure() {
        let phrase =
            literal_phrase(r#"echo "hello" OR * NOT topic:secret C:\Users\agent\file"#).unwrap();
        assert_eq!(
            phrase,
            "\"echo hello OR NOT topic secret C Users agent file\""
        );
        assert_eq!(phrase.matches('"').count(), 2);
        assert!(!phrase.contains('\\'));
        assert!(!phrase.contains('*'));
        assert!(!phrase.contains(':'));
    }

    #[test]
    fn empty_punctuation_never_becomes_an_unbounded_query() {
        assert_eq!(literal_phrase(" "), None);
        assert_eq!(literal_phrase("\\\"*()"), None);
        assert_eq!(literal_phrase(&"x".repeat(257)), None);
    }

    #[test]
    fn unicode_words_are_retained_and_long_anchors_are_bounded() {
        assert_eq!(
            literal_phrase("сервер --ошибка café"),
            Some("\"сервер ошибка café\"".into())
        );
        let phrase = literal_phrase(
            "one two three four five six seven eight nine ten eleven twelve thirteen",
        )
        .unwrap();
        assert_eq!(
            phrase,
            "\"one two three four five six seven eight nine ten eleven twelve\""
        );
    }
}

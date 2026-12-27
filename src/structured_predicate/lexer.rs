/// Yields byte offsets outside quoted text, excluding quotes and escaped characters.
fn unquoted_indices(text: &str) -> impl Iterator<Item = usize> + '_ {
    let mut quote = None;
    let mut escaped = false;
    text.char_indices().filter_map(move |(index, character)| {
        if escaped {
            escaped = false;
            return None;
        }
        if let Some(current) = quote {
            if character == '\\' {
                escaped = true;
            } else if character == current {
                quote = None;
            }
            return None;
        }
        if matches!(character, '"' | '\'') {
            quote = Some(character);
            return None;
        }
        Some(index)
    })
}

/// A word that joins comparisons, or the bounds of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Keyword {
    And,
    Or,
    Between,
}

impl Keyword {
    /// Its spellings, compared ASCII case-insensitively.
    const fn spellings(self) -> &'static [&'static str] {
        match self {
            Self::And => &["AND", "&&"],
            Self::Or => &["OR", "||"],
            Self::Between => &["BETWEEN"],
        }
    }

    /// The length of the keyword if one is at `index` of `text`: between whitespace or the
    /// text's ends, and not the value an operator compares to, as in `$.state == OR`.
    fn at(self, text: &str, index: usize) -> Option<usize> {
        let bytes = text.as_bytes();
        let spelling = self.spellings().iter().find(|spelling| {
            bytes[index..]
                .get(..spelling.len())
                .is_some_and(|word| word.eq_ignore_ascii_case(spelling.as_bytes()))
        })?;
        let is_word = (index == 0 || bytes[index - 1].is_ascii_whitespace())
            && (bytes.get(index + spelling.len())).is_none_or(u8::is_ascii_whitespace);
        let is_operand = text[..index].trim_end().ends_with(['=', '<', '>', '~']);
        (is_word && !is_operand).then_some(spelling.len())
    }
}

/// Splits `text` at every unquoted OR.
///
/// # Returns
///
/// The trimmed alternatives, including empty ones for the parser to reject.
pub(super) fn split_alternatives(text: &str) -> Vec<&str> {
    split_at_keywords(text, |index| Keyword::Or.at(text, index))
}

/// Splits `text` at every unquoted AND, except the one between the bounds of a BETWEEN.
///
/// # Returns
///
/// The trimmed clauses, including empty ones for the parser to reject.
pub(super) fn split_clauses(text: &str) -> Vec<&str> {
    let mut inside_between = false;
    split_at_keywords(text, |index| {
        if Keyword::Between.at(text, index).is_some() {
            inside_between = true;
        }
        let len = Keyword::And.at(text, index)?;
        (!std::mem::take(&mut inside_between)).then_some(len)
    })
}

/// Splits `text` where `keyword_len` gives the length of a keyword at an unquoted offset.
fn split_at_keywords(text: &str, mut keyword_len: impl FnMut(usize) -> Option<usize>) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    for index in unquoted_indices(text) {
        if let Some(len) = keyword_len(index) {
            parts.push(text[start..index].trim());
            start = index + len;
        }
    }
    parts.push(text[start..].trim());
    parts
}

/// Splits text around the first unquoted `keyword`, trimming both sides.
pub(super) fn split_keyword_once(text: &str, keyword: Keyword) -> Option<(&str, &str)> {
    let (index, len) =
        unquoted_indices(text).find_map(|index| Some((index, keyword.at(text, index)?)))?;
    Some((text[..index].trim(), text[index + len..].trim()))
}

/// Whether an unquoted AND or OR in `text` comes before a `$`, which starts another path.
pub(super) fn joins_paths(text: &str) -> bool {
    unquoted_indices(text).any(|index| {
        [Keyword::And, Keyword::Or]
            .into_iter()
            .filter_map(|keyword| keyword.at(text, index))
            .any(|len| text[index + len..].trim_start().starts_with('$'))
    })
}

/// Finds the first unquoted operator in `text`.
///
/// # Returns
///
/// The untrimmed text before it, the operator, and the untrimmed text after it.
pub(super) fn split_operator(text: &str) -> Option<(&str, &'static str, &str)> {
    // Longer operators come before the ones they start with.
    const OPERATORS: [&str; 9] = [">=", "<=", "!=", "==", "=~", "!~", ">", "<", "="];
    unquoted_indices(text).find_map(|index| {
        let split = |operator: &'static str| {
            let value = text[index..].strip_prefix(operator)?;
            Some((&text[..index], operator, value))
        };
        // `$.home=~/bin` compares a value as written.
        let is_written = |(path, operator, value): &(&str, &str, &str)| {
            *operator == "=~"
                && !path.ends_with(char::is_whitespace)
                && !value.starts_with(char::is_whitespace)
        };
        (OPERATORS.into_iter().filter_map(split)).find(|found| !is_written(found))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_quoted_tokens_and_escaped_quotes() {
        let text = r#"$.name = "a\" AND > b" AND $.count >= 2"#;
        assert_eq!(
            split_clauses(text),
            [r#"$.name = "a\" AND > b""#, "$.count >= 2"]
        );
        assert_eq!(
            split_keyword_once(text, Keyword::And),
            Some((r#"$.name = "a\" AND > b""#, "$.count >= 2"))
        );
        assert_eq!(split_operator("$['>'] >= 2"), Some(("$['>'] ", ">=", " 2")));
        assert_eq!(unquoted_indices("'a\\'b'c").collect::<Vec<_>>(), [6]);
    }

    #[test]
    fn keywords_are_words_that_no_operator_compares_to() {
        assert_eq!(
            split_clauses("$.a BETWEEN 1 AND 2 AND $.b < 3"),
            ["$.a BETWEEN 1 AND 2", "$.b < 3"]
        );
        assert_eq!(
            split_keyword_once("$.a\tbetween\t1", Keyword::Between),
            Some(("$.a", "1"))
        );
        assert_eq!(
            split_clauses("$.a = 1\tAND\t$.b = 2 && $.c = 3 AND"),
            ["$.a = 1", "$.b = 2", "$.c = 3", ""]
        );
        assert_eq!(
            split_alternatives("$.a == OR OR $.border == 1 || $.b == 'x OR y'"),
            ["$.a == OR", "$.border == 1", "$.b == 'x OR y'"]
        );
        assert_eq!(split_keyword_once("$.a = 'AND'", Keyword::And), None);
    }

    #[test]
    fn operators_split_with_or_without_operands() {
        assert_eq!(split_operator("$.a >"), Some(("$.a ", ">", "")));
        assert_eq!(split_operator("$.a >="), Some(("$.a ", ">=", "")));
        assert_eq!(split_operator("$.a =~ x"), Some(("$.a ", "=~", " x")));
        assert_eq!(split_operator("$.a=~/x"), Some(("$.a", "=", "~/x")));
        assert_eq!(split_operator("$.a"), None);
    }

    #[test]
    fn only_words_before_another_path_join_paths() {
        assert!(joins_paths("$.a=1 AND $.b=2"));
        assert!(joins_paths("$.a=1 or $.b=2"));
        assert!(!joins_paths("$.title=War AND Peace"));
        assert!(!joins_paths("$.title='x AND $.y'"));
    }

    #[test]
    fn keeps_utf8_byte_offsets_and_unterminated_quotes() {
        assert_eq!(
            split_operator("$.\u{540d} != '\u{e9}'"),
            Some(("$.\u{540d} ", "!=", " '\u{e9}'"))
        );
        assert_eq!(
            split_keyword_once("'unterminated AND x", Keyword::And),
            None
        );
        assert_eq!(unquoted_indices("x'\\").collect::<Vec<_>>(), [0]);
    }
}

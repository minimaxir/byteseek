//! Source locations and parser errors shared by Rust and Python.

use crate::{SearchError, StructuredMode};

/// The start of the line containing `offset`, and the line number, both derived from bytes.
fn line_start(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let before = &text.as_bytes()[..offset];
    let line = memchr::memchr_iter(b'\n', before).count() + 1;
    let line_start = before
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |newline| newline + 1);
    (line, line_start)
}

/// Returns the 1-based line and byte column containing `offset` in `text`.
pub(super) fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let (line, line_start) = line_start(text, offset);
    (line, offset - line_start + 1)
}

/// Returns the 1-based line and Unicode character column containing `offset` in `text`.
#[cfg(feature = "python")]
pub(super) fn character_line_column(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let (line, line_start) = line_start(text, offset);
    let column = text
        .get(line_start..offset)
        .map_or_else(|| offset - line_start + 1, |line| line.chars().count() + 1);
    (line, column)
}

/// Converts a TOML parser error to the structured error with its source location.
pub(super) fn toml_parse_error(text: &str, error: &toml_spanner::Error) -> SearchError {
    let (line, column) = line_column(text, error.span().start as usize);
    SearchError::StructuredParse {
        mode: StructuredMode::Toml,
        message: format!("{error} at line {line} column {column}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_errors_have_locations_without_reading_the_message() {
        let text = "é = @";
        let error = toml_spanner::Error::custom("line column", toml_spanner::Span::new(5, 6));

        let SearchError::StructuredParse { mode, message } = toml_parse_error(text, &error) else {
            panic!("TOML errors have their own mode");
        };

        assert_eq!(mode, StructuredMode::Toml);
        assert_eq!(message, "line column at line 1 column 6");
    }

    #[cfg(feature = "python")]
    #[test]
    fn yaml_locations_count_unicode_characters() {
        assert_eq!(character_line_column("éx", 1), (1, 2));
        assert_eq!(character_line_column("é\nx", 3), (2, 1));
    }
}

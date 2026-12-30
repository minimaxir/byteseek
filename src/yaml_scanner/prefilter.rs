use std::ops::Range;

use memchr::{memchr2_iter, memmem};

use super::find_section_end;
use super::lines::skip_inline_whitespace;
use crate::fold_ascii;
use crate::occurrences::{Needle, OccurrenceCursor, SEARCH_WINDOW};

/// Text that a sequence item must hold to be worth reading, in any way YAML may write it.
///
/// Line folding, quotes, and escapes of quotes only change the text's separators: blanks, line
/// breaks, quotes, and backslashes. So items are searched for the longest part without any, and
/// the text around it may have any separators where this text has some. All other escapes that
/// may stand for some of the text keep an item from being skipped.
#[derive(Debug)]
pub(crate) struct ItemText {
    text: Vec<u8>,
    /// Finds the part of `text` at `part`.
    finder: Needle,
    part: Range<usize>,
    folds: bool,
    /// What aliases start with if they count, or else a byte that UTF-8 never has.
    alias: u8,
    /// Bytes that no relevant escape has after its backslash, though they are common there.
    harmless: [u8; 4],
}

impl ItemText {
    /// Prepares the search for `text`.
    ///
    /// # Arguments
    ///
    /// * `text` - The text as it reads, already folded if `folds`
    /// * `folds` - Whether to ignore ASCII case
    /// * `follows_aliases` - Whether an alias counts as the value it stands for
    ///
    /// # Returns
    ///
    /// The prepared text, or `None` if it only has separators, which items can't be told by.
    pub(crate) fn new(text: &[u8], folds: bool, follows_aliases: bool) -> Option<Self> {
        let longest = text
            .split(|&byte| is_separator(byte))
            .max_by_key(|part| part.len())
            .filter(|part| !part.is_empty())?;
        let start = memmem::find(text, longest)?;
        Some(Self {
            text: text.to_vec(),
            finder: Needle::new(longest, folds),
            part: start..start + longest.len(),
            folds,
            alias: if follows_aliases { b'*' } else { 0xFF },
            harmless: [
                b'"',
                b'\\',
                b' ',
                if text.contains(&b'\n') { b' ' } else { b'n' },
            ],
        })
    }

    /// The part of the text that items are searched for.
    pub(crate) fn part(&self) -> &[u8] {
        &self.text[self.part.clone()]
    }

    /// Whether some of the text is written in `item`, given that the part it is searched for is.
    fn is_written_in(&self, bytes: &[u8], item: Range<usize>) -> bool {
        let (before, after) = (&self.text[..self.part.start], &self.text[self.part.end..]);
        self.finder.find_iter(&bytes[item.clone()]).any(|offset| {
            let start = item.start + offset;
            let end = start + self.part.len();
            self.reads_as(after.iter(), bytes[end..].iter())
                && self.reads_as(before.iter().rev(), bytes[..start].iter().rev())
        })
    }

    /// Whether `written` starts with `text`, up to the kind and number of separators.
    fn reads_as<'b>(
        &self,
        text: impl Iterator<Item = &'b u8>,
        written: impl Iterator<Item = &'b u8>,
    ) -> bool {
        let mut written = written.peekable();
        let mut in_separators = false;
        for &byte in text {
            if !is_separator(byte) {
                in_separators = false;
                if written.next().map(|&byte| self.fold(byte)) != Some(byte) {
                    return false;
                }
            } else if !in_separators {
                in_separators = true;
                if !written.next().is_some_and(|&byte| is_separator(byte)) {
                    return false;
                }
                while written.next_if(|&&byte| is_separator(byte)).is_some() {}
            }
        }
        true
    }

    fn fold(&self, byte: u8) -> u8 {
        if self.folds { fold_ascii(byte) } else { byte }
    }

    /// The first escape or alias in `range` that may stand for some of the text. Blocks are first
    /// tested for any without branches, since some files escape every other word.
    fn first_hidden(&self, bytes: &[u8], range: Range<usize>) -> Option<usize> {
        const BLOCK: usize = 128;

        range.clone().step_by(BLOCK).find_map(|start| {
            let block = bytes[start..].first_chunk::<{ BLOCK + 1 }>();
            if block.is_some_and(|block| !self.may_hide_in(block)) {
                return None;
            }
            let end = range.end.min(start + BLOCK);
            memchr2_iter(b'\\', self.alias, &bytes[start..end])
                .map(|offset| start + offset)
                .find(|&at| self.is_hidden_at(bytes, at))
        })
    }

    /// Whether `block`, which goes on for a byte more, may have what [`Self::is_hidden_at`] tells.
    #[inline(always)]
    fn may_hide_in<const LEN: usize>(&self, block: &[u8; LEN]) -> bool {
        let (alias, harmless) = (self.alias, self.harmless);
        // `|` and `&` keep the loops free of branches, so they vectorize.
        let is_marked = block[..LEN - 1].iter().fold(false, |found, &byte| {
            found | (byte == b'\\') | (byte == alias)
        });
        is_marked
            && block[..LEN - 1]
                .iter()
                .zip(&block[1..])
                .fold(false, |found, (&byte, &next)| {
                    let is_harmless = (next == harmless[0])
                        | (next == harmless[1])
                        | (next == harmless[2])
                        | (next == harmless[3]);
                    found | ((byte == b'\\') & !is_harmless) | (byte == alias)
                })
    }

    /// Whether the backslash or the start of an alias at `at` may stand for some of the text.
    fn is_hidden_at(&self, bytes: &[u8], at: usize) -> bool {
        if bytes[at] == b'*' {
            return may_be_alias(bytes, at);
        }
        let hex = |len: usize| {
            let digits = std::str::from_utf8(bytes.get(at + 2..at + 2 + len)?).ok()?;
            u32::from_str_radix(digits, 16).ok()
        };
        let code = match bytes.get(at + 1) {
            Some(b'\n' | b'\r') => return self.joins_lines_at(bytes, at),
            Some(b'x') => hex(2),
            Some(b'u') => hex(4),
            Some(b'U') => hex(8),
            Some(b'/') => Some(u32::from(b'/')),
            Some(b'0') => Some(0),
            Some(b'a') => Some(0x07),
            Some(b'b') => Some(0x08),
            Some(b't' | b'\t') => Some(0x09),
            Some(b'n') => Some(0x0A),
            Some(b'v') => Some(0x0B),
            Some(b'f') => Some(0x0C),
            Some(b'r') => Some(0x0D),
            Some(b'e') => Some(0x1B),
            Some(b'N') => Some(0x85),
            Some(b'_') => Some(0xA0),
            Some(b'L') => Some(0x2028),
            Some(b'P') => Some(0x2029),
            _ => None,
        };
        code.and_then(char::from_u32).is_some_and(|mut escaped| {
            if self.folds {
                escaped.make_ascii_lowercase();
            }
            let mut encoded = [0; 4];
            memmem::find(&self.text, escaped.encode_utf8(&mut encoded).as_bytes()).is_some()
        })
    }

    /// Whether the text may go on across the backslash at `at`, which joins its line to the next
    /// one. Text with separators there is found as it is written.
    fn joins_lines_at(&self, bytes: &[u8], at: usize) -> bool {
        let next_line = at + 1 + usize::from(bytes[at + 1] == b'\r') + 1;
        let next = bytes.get(skip_inline_whitespace::<true>(bytes, next_line));
        let (Some(&next), Some(&last)) = (next, bytes[..at].last()) else {
            return false;
        };
        let joined = [self.fold(last), self.fold(next)];
        !joined.iter().any(|&byte| is_separator(byte))
            && memmem::find(&self.text, &joined).is_some()
    }
}

/// Whether `byte` is written in other ways, or in other numbers, than it reads.
fn is_separator(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\'' | b'"' | b'\\')
}

/// Whether the `*` at `at` is where an alias can start, and before a name.
fn may_be_alias(bytes: &[u8], at: usize) -> bool {
    let starts = at == 0
        || matches!(
            bytes[at - 1],
            b' ' | b'\t' | b'\n' | b'[' | b'{' | b',' | b':'
        );
    starts
        && (bytes.get(at + 1))
            .is_some_and(|&next| next.is_ascii_alphanumeric() || matches!(next, b'_' | b'-'))
}

/// Finds the sequence items without an [`ItemText`], for items visited in document order.
#[derive(Debug)]
pub(super) struct ItemFilter<'a> {
    text: &'a ItemText,
    bytes: &'a [u8],
    parts: OccurrenceCursor<'a>,
    /// Nothing from the last item asked about up to here may hide the text.
    clear_to: usize,
    /// What is at `clear_to` may hide it.
    is_hidden: bool,
}

impl<'a> ItemFilter<'a> {
    pub(super) fn new(text: &'a ItemText, bytes: &'a [u8]) -> Self {
        Self {
            text,
            bytes,
            parts: OccurrenceCursor::new(&text.finder, bytes),
            clear_to: 0,
            is_hidden: false,
        }
    }

    /// Returns the end of the sequence item at `indent` if it can't hold the text.
    pub(super) fn skipped_item_end(
        &mut self,
        (item_start, content_start): (usize, usize),
        indent: usize,
    ) -> Option<usize> {
        let bytes = self.bytes;
        let end_within = |limit| find_section_end::<64>(bytes, content_start, indent, limit);
        let end = match self.parts.skippable_end(item_start, end_within) {
            Some(end) => end,
            None if self.text.part.len() == self.text.text.len() => return None,
            None => {
                let end = end_within(bytes.len()).unwrap_or(bytes.len());
                if self.text.is_written_in(bytes, item_start..end) {
                    return None;
                }
                end
            }
        };
        (!self.may_be_hidden_in(item_start..end)).then_some(end)
    }

    /// Whether `item` has an escape or an alias that may stand for some of the text. Items share
    /// a search until the scan passes what it found.
    fn may_be_hidden_in(&mut self, item: Range<usize>) -> bool {
        if self.clear_to < item.start {
            self.clear_to = item.start;
            self.is_hidden = false;
        }
        while self.clear_to < item.end && !self.is_hidden {
            let from = self.clear_to;
            let to = item.end.max(from + SEARCH_WINDOW).min(self.bytes.len());
            let hidden = self.text.first_hidden(self.bytes, from..to);
            self.is_hidden = hidden.is_some();
            self.clear_to = hidden.unwrap_or(to);
        }
        self.clear_to < item.end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether an item that holds the scalar `written` may be skipped in a search for `text`.
    fn is_skipped(text: &str, written: &str, follows_aliases: bool) -> bool {
        let document = format!("- a: {written}\n- b\n");
        let text = ItemText::new(text.as_bytes(), false, follows_aliases).expect("text to find");
        let end = ItemFilter::new(&text, document.as_bytes()).skipped_item_end((0, 2), 0);
        assert!(end.is_none_or(|end| end == document.len() - 4));
        end.is_some()
    }

    #[test]
    fn items_are_read_however_the_text_is_written_in_them() {
        for (text, written) in [
            ("two three", "one two three"),
            ("two three", "one two\n    three"),
            ("two three", "'one two  \r\n\n    three'"),
            ("two three", ">-\n    one two\n    three"),
            ("two three", "\"one two\\\n    \\ three\""),
            ("two three", "\"one tw\\\n    o three\""),
            ("two three", "\"one tw\\\r\n  \to three\""),
            ("two\nthree", "|\n    two\n    three"),
            ("two\nthree", "\"two\\nthree\""),
            (" two ", "one\n    two\n    three"),
            ("it's", "'it''s'"),
            ("say \"hi\"", "\"say \\\"hi\\\"\""),
            ("a\\b", "\"a\\\\b\""),
            ("a/b", "\"a\\/b\""),
            ("caf\u{e9}", "\"caf\\xE9\""),
            ("caf\u{e9}", "\"caf\\u00e9\""),
            ("\u{1f600}!", "\"\\U0001F600!\""),
            ("abc", "\"\\x61bc\""),
            ("a\tb", "\"a\\tb\""),
        ] {
            assert!(!is_skipped(text, written, false), "{text:?} in {written:?}");
        }
    }

    #[test]
    fn items_without_the_text_are_skipped_whatever_else_they_escape() {
        for (text, written) in [
            ("two three", "three\n    two"),
            ("two three", "twothree"),
            ("two three", "\"\\\"three\\\" two\\n\""),
            ("nginx", "\"caf\\xE9 \\u00e9 \\n \\/ \\\" \\\\ \\.\""),
            ("nginx", "|\n    docker build \\\n      --tag ngin"),
            ("nginx", "\"ngi\\\n    x\""),
            ("nginx", "\"\\xZZ \\u12\""),
        ] {
            assert!(is_skipped(text, written, true), "{text:?} in {written:?}");
        }
    }

    #[test]
    fn items_with_aliases_are_read_only_if_those_count() {
        for written in ["*shared", "[1, *shared]", "\n    <<: *shared"] {
            assert!(!is_skipped("text", written, true), "{written:?}");
            assert!(is_skipped("text", written, false), "{written:?}");
        }
        for written in ["2 * 3", "**bold**", "a*b", "'*/5 * * * *'"] {
            assert!(is_skipped("text", written, true), "{written:?}");
        }
    }

    #[test]
    fn folded_text_is_found_in_either_case_of_ascii_letters() {
        let text = ItemText::new(b"big cat", true, false).expect("text to find");
        let is_skipped = |document: &str| {
            let mut filter = ItemFilter::new(&text, document.as_bytes());
            filter.skipped_item_end((0, 2), 0).is_some()
        };

        assert!(!is_skipped("- A BIG\n  Cat\n"));
        assert!(!is_skipped("- \"b\\x49g cat\"\n"));
        assert!(is_skipped("- A BIG dog, a cat\n"));
    }

    #[test]
    fn escapes_hide_text_only_from_the_items_that_have_them() {
        // The last item's escape is past the first window that is searched.
        let filler = "x".repeat(SEARCH_WINDOW + 10);
        let document = format!("- a\n- \"\\x74wo\"\n- {filler}\n- b\n- \"\\x74wo\"\n");
        let text = ItemText::new(b"two", false, false).expect("text to find");
        let mut filter = ItemFilter::new(&text, document.as_bytes());

        let mut start = 0;
        let skipped = document.lines().map(|line| {
            let end = filter.skipped_item_end((start, start + 2), 0);
            start += line.len() + 1;
            assert!(end.is_none_or(|end| end == start));
            end.is_some()
        });

        assert_eq!(
            skipped.collect::<Vec<_>>(),
            [true, false, true, true, false]
        );
    }

    #[test]
    fn items_are_searched_for_the_longest_part_between_separators() {
        let part = |text: &str| {
            let text = ItemText::new(text.as_bytes(), false, false)?;
            Some(String::from_utf8_lossy(text.part()).into_owned())
        };

        assert_eq!(part("in the \"house\""), Some("house".to_owned()));
        assert_eq!(part("nginx"), Some("nginx".to_owned()));
        assert_eq!(part(""), None);
        assert_eq!(part(" \n'\\"), None);
    }
}

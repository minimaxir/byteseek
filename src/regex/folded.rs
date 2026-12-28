//! Sets of literals in any case, found by one automaton in text whose case is folded.
//!
//! As an expression, a letter in both cases is an alternation. A set of thousands of words then
//! compiles to so many states that threads, which each build the ones they meet, spend most of
//! their time on that. Folding the text instead leaves plain words, whose automaton is built
//! once and shared.

use std::ops::Range;

use aho_corasick::{AhoCorasick, AhoCorasickKind, MatchKind};
use hashbrown::HashMap;
use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};

use crate::{CaseMode, Match, WholeWords, line_end_from};

/// Two-byte characters: those that start with `0xC2` to `0xDF`.
const TWO_BYTE_CHARACTERS: usize = 0x800;
/// Most text folded at once, to stay in fast memory.
const WINDOW: usize = 64 * 1024;

/// Most bytes of literals compiled to an automaton that is fast but large.
const MOST_DFA_BYTES: usize = 16 * 1024;

/// Finds literals in any case, as Unicode's simple case folding pairs characters.
#[derive(Debug)]
pub(super) struct FoldedLiterals {
    automaton: AhoCorasick,
    /// Picks the matches that are whole words, if only those are to be found.
    words: Option<WholeWords>,
    ascii: [u8; 128],
    /// What each two-byte character is folded to, by its code point.
    two_bytes: Box<[[u8; 2]; TWO_BYTE_CHARACTERS]>,
    /// Longer characters folded to ones of their length.
    longer: HashMap<char, char>,
    /// Characters folded to ones of another length, like the Kelvin sign to `k`. Lines with
    /// one, which are rare, are searched on their own.
    resized: HashMap<char, char>,
    /// Bytes that `resized` characters start with.
    resized_starts: [bool; 256],
}

/// The characters that `character` is in another case, and itself.
fn variants(character: char) -> Vec<char> {
    let mut class = ClassUnicode::new([ClassUnicodeRange::new(character, character)]);
    class.case_fold_simple();
    class
        .iter()
        .flat_map(|range| range.start()..=range.end())
        .collect()
}

impl FoldedLiterals {
    /// Compiles `literals`, of which earlier ones win, to match only as whole words if
    /// `whole_word`. `None` if they can't be: if one is empty or has a line ending, or if they
    /// are too many.
    pub(super) fn new(literals: &[&str], whole_word: bool) -> Option<Self> {
        if literals
            .iter()
            .any(|literal| literal.is_empty() || literal.contains(['\n', '\r']))
        {
            return None;
        }
        let mut folds: HashMap<char, char> = HashMap::new();
        let mut folded = Self {
            automaton: AhoCorasick::new([""; 0]).ok()?,
            words: None,
            ascii: std::array::from_fn(|byte| byte as u8),
            two_bytes: Box::new(std::array::from_fn(|code| {
                [0xC0 | (code >> 6) as u8, 0x80 | (code & 0x3F) as u8]
            })),
            longer: HashMap::new(),
            resized: HashMap::new(),
            resized_starts: [false; 256],
        };
        for character in literals.iter().flat_map(|literal| literal.chars()) {
            if folds.contains_key(&character) {
                continue;
            }
            let variants = variants(character);
            // The shortest characters are by far the most common.
            let to = *variants.iter().min_by_key(|variant| variant.len_utf8())?;
            for from in variants {
                folds.insert(from, to);
                folded.fold(from, to);
            }
        }
        let fold = |literal: &&str| {
            let folded = literal.chars().map(|character| folds[&character]);
            folded.collect::<String>().into_bytes()
        };
        let literals: Vec<Vec<u8>> = literals.iter().map(fold).collect();
        let is_small = literals.iter().map(Vec::len).sum::<usize>() <= MOST_DFA_BYTES;
        // Case variants of a character are all word characters or none is, so words are picked
        // from folded text.
        folded.words = whole_word.then(|| WholeWords::new(&literals, CaseMode::Sensitive, true));
        folded.automaton = AhoCorasick::builder()
            .match_kind(if whole_word {
                MatchKind::LeftmostLongest
            } else {
                MatchKind::LeftmostFirst
            })
            .kind(is_small.then_some(AhoCorasickKind::DFA))
            .build(literals)
            .ok()?;
        Some(folded)
    }

    /// Has the character `from` folded to `to`.
    fn fold(&mut self, from: char, to: char) {
        let mut bytes = [0; 4];
        match (from.len_utf8(), to.len_utf8()) {
            (1, 1) => self.ascii[from as usize] = to as u8,
            (2, 2) => {
                to.encode_utf8(&mut bytes);
                self.two_bytes[from as usize] = [bytes[0], bytes[1]];
            }
            (from_len, to_len) if from_len == to_len => {
                self.longer.insert(from, to);
            }
            _ => {
                self.resized.insert(from, to);
                self.resized_starts[usize::from(from.encode_utf8(&mut bytes).as_bytes()[0])] = true;
            }
        }
    }

    /// Passes the matches in `haystack` to `visit` in order. It returns where to go on
    /// searching, at the end of the match or later, or `None` to end the search.
    pub(super) fn visit(&self, haystack: &[u8], mut visit: impl FnMut(Match) -> Option<usize>) {
        let mut folded = Vec::with_capacity(WINDOW.min(haystack.len()));
        let mut from = 0;
        while from < haystack.len() {
            let end = haystack.len().min(from + WINDOW);
            let end = haystack.len().min(line_end_from(haystack, end) + 1);
            folded.clear();
            let odd = self.fold_text(&haystack[from..end], &mut folded);
            // Searches up to the line that can't be folded in place, if any, then that line.
            let line = odd.map(|at| {
                let at = from + at;
                let start = memchr::memrchr(b'\n', &haystack[from..at]);
                start.map_or(from, |at| from + at + 1)..line_end_from(haystack, at)
            });
            let plain_end = line.as_ref().map_or(end, |line| line.start);
            let Some(next) = self.visit_folded(&folded[..plain_end - from], from, &mut visit)
            else {
                return;
            };
            from = next.max(from.max(plain_end));
            if let Some(line) = line {
                from = line.end + 1;
                if self.visit_resized(haystack, line, &mut visit).is_none() {
                    return;
                }
            }
        }
    }

    /// Passes the matches in `folded`, text from `offset` on, to `visit`, and returns where to
    /// go on searching.
    fn visit_folded(
        &self,
        folded: &[u8],
        offset: usize,
        visit: &mut impl FnMut(Match) -> Option<usize>,
    ) -> Option<usize> {
        let find = |from| {
            let input = aho_corasick::Input::new(folded).range(from..);
            self.automaton.find(input)
        };
        let mut visit = |start, end, pattern_index| {
            visit(Match {
                start: offset + start,
                end: offset + end,
                pattern_index,
            })
            .map(|next| next - offset)
        };
        if let Some(words) = &self.words {
            let mut visit = |word: Match| visit(word.start, word.end, word.pattern_index);
            return words
                .visit(folded, find, &mut visit)
                .map(|end| offset + end);
        }
        let mut at = 0;
        while at < folded.len()
            && let Some(found) = find(at)
        {
            at = visit(found.start(), found.end(), found.pattern().as_usize())?;
        }
        Some(offset + at)
    }

    /// Does what [`Self::visit_folded`] does for a line with characters of another length than
    /// those they are folded to.
    #[cold]
    fn visit_resized(
        &self,
        haystack: &[u8],
        line: Range<usize>,
        visit: &mut impl FnMut(Match) -> Option<usize>,
    ) -> Option<usize> {
        use bstr::ByteSlice;

        let mut folded = Vec::with_capacity(line.len());
        // Where each byte of the folded line comes from.
        let mut origins = Vec::with_capacity(line.len() + 1);
        for (start, end, character) in haystack[line.clone()].char_indices() {
            let written = &haystack[line.start + start..line.start + end];
            let before = folded.len();
            match self.resized.get(&character) {
                Some(to) if character.len_utf8() == written.len() => {
                    folded.extend_from_slice(to.encode_utf8(&mut [0; 4]).as_bytes());
                }
                _ => {
                    self.fold_text(written, &mut folded);
                }
            }
            origins.extend((before..folded.len()).map(|_| line.start + start));
        }
        origins.push(line.end);
        self.visit_folded(&folded, 0, &mut |found| {
            let next = visit(Match {
                start: origins[found.start],
                end: origins[found.end],
                pattern_index: found.pattern_index,
            })?;
            Some(
                origins
                    .partition_point(|&origin| origin < next)
                    .max(found.end),
            )
        })
    }

    /// Appends `text` with its case folded to `folded`, byte for byte, up to a character that
    /// takes another length, whose offset it returns. Text after that is appended as it is.
    fn fold_text(&self, text: &[u8], folded: &mut Vec<u8>) -> Option<usize> {
        const BLOCK: usize = 16;
        let start = folded.len();
        folded.extend_from_slice(text);
        let folded = &mut folded[start..];
        let mut at = 0;
        while let Some(rest) = folded.get_mut(at..)
            && let Some(&byte) = rest.first()
        {
            if byte < 0x80 {
                if let Some(block) = rest.first_chunk_mut::<BLOCK>()
                    && block.is_ascii()
                {
                    *block = block.map(|byte| self.ascii[usize::from(byte)]);
                    at += BLOCK;
                } else {
                    rest[0] = self.ascii[usize::from(byte)];
                    at += 1;
                }
                continue;
            }
            if self.resized_starts[usize::from(byte)] && self.is_resized(rest) {
                return Some(at);
            }
            if let [first @ 0xC2..=0xDF, next @ 0x80..=0xBF, ..] = rest {
                let code = usize::from(*first & 0x1F) << 6 | usize::from(*next & 0x3F);
                [*first, *next] = self.two_bytes[code];
                at += 2;
                continue;
            }
            let (character, len) = bstr::decode_utf8(&*rest);
            if let Some(to) = character.and_then(|character| self.longer.get(&character)) {
                to.encode_utf8(rest);
            }
            at += len;
        }
        None
    }

    fn is_resized(&self, text: &[u8]) -> bool {
        let (character, _) = bstr::decode_utf8(text);
        character.is_some_and(|character| self.resized.contains_key(&character))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(literals: &[&str], text: &str) -> Vec<(usize, usize, usize)> {
        let literals = FoldedLiterals::new(literals, false).expect("the literals compile");
        let mut found = Vec::new();
        literals.visit(text.as_bytes(), |matched| {
            found.push((matched.start, matched.end, matched.pattern_index));
            Some(matched.end)
        });
        found
    }

    #[test]
    fn characters_match_in_any_case_and_length() {
        assert_eq!(
            found(&["при", "ИВ"], "ПРИВЕТ\nпрИв ив"),
            [(0, 6, 0), (13, 19, 0), (22, 26, 1)]
        );
        // The Kelvin sign and the long s take more bytes than `k` and `s`.
        assert_eq!(
            found(&["task", "x"], "a TASK\nX ta\u{17f}\u{212a} x\nx"),
            [(2, 6, 0), (7, 8, 1), (9, 16, 0), (17, 18, 1), (19, 20, 1)]
        );
        assert_eq!(
            found(&["ω", "\u{10d0}"], "\u{2126}Ω\u{1c90}"),
            [(0, 3, 0), (3, 5, 0), (5, 8, 1)]
        );
    }

    #[test]
    fn text_of_many_windows_is_searched_whole() {
        let line = "Слово и СЛОВО, wor\u{212a} work\n";
        let text = line.repeat(8000);
        let expected = (0..8000).flat_map(|index| {
            let at = index * line.len();
            [
                (at, at + 10, 0),
                (at + 14, at + 24, 0),
                (at + 26, at + 32, 1),
                (at + 33, at + 37, 1),
            ]
        });
        assert_eq!(
            found(&["слово", "WORK"], &text),
            expected.collect::<Vec<_>>()
        );
    }

    #[test]
    fn literals_without_text_or_with_line_endings_are_left_out() {
        for literal in ["", "a\nb", "a\r"] {
            assert!(FoldedLiterals::new(&["x", literal], false).is_none());
        }
    }
}

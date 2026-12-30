//! Fits text to columns of a terminal without losing what tells it apart.

use std::iter;
use std::ops::Range;

use unicode_width::UnicodeWidthChar;

use crate::cli::layout::picture;

/// Stands for text that is left out.
pub const ELLIPSIS: &str = "\u{2026}";
/// Columns a tab takes.
pub const TAB_WIDTH: usize = 4;
/// Most columns of a cut line's start before its matches, enough for a timestamp and level.
const HEAD: usize = 72;
/// Fewest columns that a match in a cut line gets with what is around it.
const EXCERPT: usize = 16;
/// Most columns of a match that a cut line keeps whole before it gives up its end or start.
const WHOLE_MATCH: usize = 64;

/// Display columns of `text` as rendered: tabs expanded, control characters as one symbol.
pub fn columns(text: &str) -> usize {
    text.chars().map(char_columns).sum()
}

/// Display columns of `character` as rendered.
pub fn char_columns(character: char) -> usize {
    match character {
        '\t' => TAB_WIDTH,
        _ if picture(character).is_some() => 1,
        _ => character.width().unwrap_or(0),
    }
}

/// Splits a jq path before its last key or index: `.key`, `["key"]`, or `[index]`.
pub fn split_leaf(path: &str) -> (&str, &str) {
    let mut leaf = 0;
    let (mut quoted, mut escaped) = (false, false);
    for (at, byte) in path.bytes().enumerate() {
        if quoted {
            quoted = escaped || byte != b'"';
            escaped = !escaped && byte == b'\\';
        } else if matches!(byte, b'.' | b'[') {
            leaf = at;
        } else {
            quoted = byte == b'"';
        }
    }
    path.split_at(leaf)
}

/// Chooses what to show of a line that is too long: its start, which tells when and what, the
/// first match of each pattern with some of what precedes it and more of what follows, which
/// often explains it, and the line's end. In little room the line's end, then its start, make
/// way for whole matches, but long matches are cut before they hide those of other patterns.
///
/// # Arguments
///
/// * `offsets` - The column where each character starts, then where the line ends
/// * `starts_word` - Whether a word or the line's end starts at this character
/// * `matches` - The matches as ranges of characters and their patterns, in order
/// * `room` - The columns there are, for an ellipsis per piece left out as well
///
/// # Returns
///
/// Ranges of characters, in order.
pub fn excerpts(
    offsets: &[usize],
    starts_word: impl Fn(usize) -> bool,
    matches: &[(Range<usize>, usize)],
    room: usize,
) -> Vec<Range<usize>> {
    let end = offsets.len() - 1;
    let last_by = |column: usize| offsets.partition_point(|&offset| offset <= column) - 1;
    // The characters within `columns`, without parts of words unless those are long.
    let within = |columns: Range<usize>, whole: Range<usize>| {
        let start = offsets.partition_point(|&offset| offset < columns.start);
        let until = last_by(columns.end);
        let start_word = (start..whole.start.min(start + EXCERPT)).find(|&at| starts_word(at));
        let end_word = (whole.end.max(until.saturating_sub(EXCERPT))..until + 1)
            .rev()
            .find(|&at| starts_word(at));
        start_word.unwrap_or(start)..end_word.unwrap_or(until.max(whole.end))
    };
    let tail = room / 6;
    let mut firsts: Vec<&(Range<usize>, usize)> = Vec::new();
    for found in matches {
        if firsts.iter().all(|first| first.1 != found.1) {
            firsts.push(found);
        }
    }
    let head = if firsts.is_empty() {
        room - tail - 1
    } else {
        HEAD.min(room / 3)
    };
    firsts.truncate((room.saturating_sub(1) / (EXCERPT + 1)).max(1));
    // The first `head` and last `tail` columns, and `share` for each match with at least
    // `whole` columns of it, joining pieces that meet.
    let with = |(head, tail, whole): (usize, usize, usize), share: usize| {
        let mut ranges = Vec::with_capacity(firsts.len() + 2);
        if head > 0 {
            ranges.push(within(0..head, 0..0));
        }
        if tail > 0 {
            ranges.push(within(offsets[end] - tail..offsets[end], end..end));
        }
        ranges.extend(firsts.iter().map(|(span, _)| {
            let column = offsets[span.start];
            let most = last_by(column + whole);
            let from = column.saturating_sub(share / 4);
            within(from..from + share, span.start..span.end.min(most))
        }));
        ranges.sort_unstable_by_key(|range| range.start);
        let mut shown: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
        for range in ranges {
            match shown.last_mut().filter(|last| range.start <= last.end) {
                Some(last) => last.end = last.end.max(range.end),
                None => shown.push(range),
            }
        }
        shown
    };
    let fits = |shown: &Vec<Range<usize>>| {
        let mut used = 0;
        let mut last = 0;
        for range in shown {
            used += usize::from(range.start > last) + offsets[range.end] - offsets[range.start];
            last = range.end;
        }
        used + usize::from(last < end) <= room
    };
    let little = if room < 2 * HEAD { 0 } else { head };
    let part = EXCERPT * 3 / 4;
    let parts = [
        (head, tail, WHOLE_MATCH),
        (head, 0, WHOLE_MATCH),
        (little, 0, WHOLE_MATCH),
        (head, tail, part),
        (head, 0, part),
        (0, 0, part),
    ];
    let shares = || (EXCERPT..room + 1).step_by(room / 64 + 1).rev();
    (parts.into_iter())
        .flat_map(|parts| shares().map(move |share| (parts, share)))
        .map(|(parts, share)| with(parts, share))
        .find(|shown| !shown.is_empty() && fits(shown))
        .unwrap_or_else(|| {
            let start = firsts.first().map_or(0, |(span, _)| span.start);
            let most = room.saturating_sub(2 * columns(ELLIPSIS));
            iter::once(start..last_by(offsets[start] + most)).collect()
        })
}

/// How well a row can end after a character.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Break {
    /// Inside a word.
    Inside,
    /// At a symbol inside a match, which is only for matches longer than a row.
    Match,
    /// At a symbol or the end of a match.
    Symbol,
    /// At a space.
    Space,
    /// Between parts of a path, which is worth a short row.
    Part,
}

/// Breaks characters of the given `widths` into rows, each at the last of the best places in
/// its last quarter, or else half, but between parts of a path wherever there are any, and
/// before that if it keeps a word whole.
///
/// # Arguments
///
/// * `widths` - Columns of each character, and how well a row can end after it
/// * `first` - Columns of the first row
/// * `rest` - Columns of each row after it
///
/// # Returns
///
/// The range of characters on each row.
pub fn wrapped(widths: &[(usize, Break)], first: usize, rest: usize) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let (mut start, mut used, mut limit) = (0, 0, first);
    let mut at = 0;
    while at < widths.len() {
        let (width, _) = widths[at];
        if used + width > limit && at > start {
            let parts = [(1, Break::Part), (4, Break::Symbol), (2, Break::Symbol)];
            let best = parts.into_iter().find_map(|(part, least)| {
                // The last of equals is the greatest.
                let best = (at - (at - start) / part..at).max_by_key(|&at| widths[at].1);
                best.filter(|&best| widths[best].1 >= least)
            });
            // A short row is better than a broken word, if the word fits the next one.
            let best = best.or_else(|| {
                let last = (start..at).rev().find(|&at| widths[at].1 > Break::Match)?;
                let mut word = 0;
                let ends = widths[last + 1..].iter().find(|&&(width, ends)| {
                    word += width;
                    word > rest || ends > Break::Match
                });
                (ends.is_none() || word <= rest).then_some(last)
            });
            let best = best.or_else(|| {
                let half = at - (at - start) / 2..at;
                half.rev().find(|&at| widths[at].1 == Break::Match)
            });
            let end = best.map_or(at, |best| best + 1);
            rows.push(start..end);
            (start, at, used, limit) = (end, end, 0, rest);
            continue;
        }
        used += width;
        at += 1;
    }
    rows.push(start..widths.len());
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What [`excerpts`] shows of `text`, whose matches of `needles` are marked.
    fn excerpt(text: &str, needles: &[&str], room: usize) -> String {
        let mut matches: Vec<_> = (needles.iter().enumerate())
            .flat_map(|(pattern, needle)| {
                let found = text.match_indices(needle);
                found.map(move |(start, found)| (start..start + found.len(), pattern))
            })
            .collect();
        matches.sort_by_key(|(span, _)| span.start);
        let offsets: Vec<usize> = (0..=text.len()).collect();
        let shown = excerpts(
            &offsets,
            |at| !text[..at].ends_with(|last: char| last.is_alphanumeric()),
            &matches,
            room,
        );
        let mut cut = String::new();
        let mut last = 0;
        for range in shown {
            if range.start > last {
                cut.push_str(ELLIPSIS);
            }
            last = range.end;
            cut.push_str(&text[range]);
        }
        if last < text.len() {
            cut.push_str(ELLIPSIS);
        }
        cut
    }

    #[test]
    fn cut_lines_keep_their_start_and_each_pattern_once() {
        let filler = "-".repeat(60);
        let text = format!(
            "2026-12-27T09:00:15Z WARN job=1041 {filler} retry {filler} retry {filler} timeout {filler}"
        );

        let cut = excerpt(&text, &["retry", "timeout"], 100);

        assert!(cut.starts_with("2026-12-27T09:00:15Z WARN"), "{cut}");
        assert!(cut.contains("retry") && cut.contains("timeout"), "{cut}");
        assert!(columns(&cut) <= 100, "{cut}");
    }

    #[test]
    fn little_room_goes_to_matches_that_the_start_lacks() {
        let filler = "-".repeat(60);
        let text = format!("09:00 ERROR {filler} refused {filler}");

        let cut = excerpt(&text, &["ERROR", "refused"], 60);

        assert!(cut.contains("ERROR") && cut.contains("refused"), "{cut}");
        let name = "eq_ignore_ascii_case";
        let text = format!("{}window.{name}(needle) {filler}", " ".repeat(20));
        assert!(excerpt(&text, &[name], 40).contains(name));
    }

    #[test]
    fn the_least_room_shows_some_of_a_match() {
        for text in [
            format!("xxQ{}", "x".repeat(30)),
            "pub fn builder() -> Q {}".to_owned(),
        ] {
            for room in 3..text.len() {
                let cut = excerpt(&text, &["Q"], room);

                assert!(cut.contains('Q') && columns(&cut) <= room, "{room}: {cut}");
            }
        }
    }

    #[test]
    fn as_many_patterns_show_as_have_room() {
        let names: Vec<String> = (0..16).map(|index| format!("k{index:02}_ZZZZ")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let text = format!("start {} end", names.join(&" w".repeat(100)));
        for room in 18..400 {
            let cut = excerpt(&text, &names, room);

            let shown = names.iter().filter(|&&name| cut.contains(name)).count();
            assert!(shown >= names.len().min((room - 1) / 17), "{room}: {cut}");
            assert!(columns(&cut) <= room, "{room}: {cut}");
        }
    }

    #[test]
    fn long_matches_leave_room_for_others() {
        let trace = "at Gateway.charge ".repeat(40);
        let text = format!("09:00 INFO {trace} id=5b17 {trace} user=u_8812 {trace}");
        for room in [80, 120, 320] {
            let cut = excerpt(&text, &[&trace, "id=5b17", "u_8812"], room);

            assert!(cut.starts_with("09:00 INFO at Gateway"), "{room}: {cut}");
            assert!(
                cut.contains("id=5b17") && cut.contains("u_8812"),
                "{room}: {cut}"
            );
        }
    }

    #[test]
    fn what_follows_a_match_is_shown_before_what_is_around_it() {
        let ids = "span=8f3a ".repeat(12);
        let text = format!("09:00 ERROR {ids}refused by db-7: it is in recovery mode {ids}");

        let cut = excerpt(&text, &["refused"], 120);

        assert!(cut.starts_with("09:00 ERROR"), "{cut}");
        assert!(
            cut.contains("refused by db-7: it is in recovery mode"),
            "{cut}"
        );
    }

    #[test]
    fn excerpts_never_exceed_their_room() {
        let text = format!("start {} hit {} hit end", "a".repeat(50), "b".repeat(50));
        for needles in [
            &["hit"][..],
            &["start", "hit", "end"],
            &["a", "b"],
            &[&text],
            &[],
        ] {
            for room in 12..text.len() {
                let cut = excerpt(&text, needles, room);
                assert!(columns(&cut) <= room, "{room} {needles:?}: {cut}");
            }
        }
    }

    #[test]
    fn leaves_are_the_last_key_or_index() {
        assert_eq!(split_leaf(r#"$.a["x.y[0]"]"#), ("$.a", r#"["x.y[0]"]"#));
        assert_eq!(split_leaf("$.a[3]"), ("$.a", "[3]"));
        assert_eq!(split_leaf("$"), ("", "$"));
    }

    #[test]
    fn rows_break_at_spaces_or_symbols_near_their_end() {
        let text = "one two three four.fivesixseven";
        let widths: Vec<_> = text
            .chars()
            .map(|character| {
                let ends = match character {
                    ' ' => Break::Space,
                    '.' => Break::Symbol,
                    _ => Break::Inside,
                };
                (1, ends)
            })
            .collect();
        let rows: Vec<&str> = (wrapped(&widths, 10, 8).into_iter())
            .map(|row| &text[row])
            .collect();

        assert_eq!(rows, ["one two ", "three ", "four.", "fivesixs", "even"]);
    }
}
